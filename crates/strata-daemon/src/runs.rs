//! `daemon_status.runs` (feature `daemon_status.runs`): what the requests and
//! background passes that do long work are doing, line by line, while they go
//! on and for a while after.
//!
//! `activity[]` has the current step of what goes on now, and `stages` adds up
//! what has ended. A run keeps both in order. Its sections are its activities:
//! a publish per repo, a move per session and repo, and so on. Its entries say
//! when a section began, took its next step and ended, and which stages took
//! long in it. An operation is listed from its first section on, so a read or
//! a refused request never is.
//!
//! Everything here is in memory and of bounded size. The mutex is a leaf: held
//! only to add, change or copy, never across other work.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_types::stage::{Stage, Watch};
use strata_types::{Code, StrataError, serde_rfc3339};

use crate::activity::{Activity, Kind, ms};
use crate::handlers;
use crate::locks::{self, Origin};
use crate::stages::Subject;

/// Ended runs kept of each origin: a pass must not push out what somebody
/// asked for. All sessions share them.
const KEPT: usize = 20;
/// Entries kept of one run; the oldest go first.
const ENTRIES: usize = 300;
/// Sections kept of one run; the oldest ended ones go first.
const SECTIONS: usize = 100;
/// Characters kept of the message of a run that failed.
const MESSAGE: usize = 1000;

/// How long `stage` has to take to be worth an entry.
fn least(stage: Stage) -> Duration {
    match stage {
        Stage::Check => Duration::ZERO,
        Stage::LockWait | Stage::Scan => Duration::from_millis(50),
        _ => Duration::from_millis(250),
    }
}

/// Whether `stage` is told of when it begins. The others are, once they have
/// ended: there are thousands of them, on many threads.
fn live(stage: Stage) -> bool {
    !matches!(stage, Stage::Clone | Stage::Hash | Stage::StoreTx)
}

#[derive(Clone)]
struct Run {
    id: u64,
    method: String,
    origin: Origin,
    about: Subject,
    started: SystemTime,
    from: Instant,
    /// It is its only section, begun outside any operation, and ends with it.
    alone: bool,
    error: Option<Failure>,
    failed: bool,
    ended: Option<Instant>,
    sections: VecDeque<Section>,
    entries: VecDeque<Entry>,
    next_entry: u64,
    /// How many entries were let go to keep the bounds.
    dropped: u64,
}

/// The error that a run ended with.
#[derive(Clone)]
struct Failure {
    code: Code,
    /// Its `detail.reason`. An install that failed for certain is `Unknown`
    /// too, and this tells the two apart.
    reason: Option<String>,
    message: String,
    /// Which piece of a pass's work it stopped.
    at: Subject,
}

#[derive(Clone)]
struct Section {
    /// Its activity's.
    id: u64,
    work: Activity,
    /// Where it began: what that thread does meanwhile is part of it.
    thread: ThreadId,
    ended: Option<Instant>,
}

#[derive(Clone)]
struct Entry {
    id: u64,
    at: Instant,
    section: Option<u64>,
    what: What,
}

#[derive(Clone)]
enum What {
    Begin,
    Step(String),
    /// `took` is `None` while it goes on.
    Stage {
        stage: Stage,
        about: Option<String>,
        took: Option<Duration>,
    },
    End,
}

impl Failure {
    fn json(&self) -> Value {
        json!({
            "code": self.code,
            "reason": self.reason,
            "message": self.message,
            "session": self.at.session,
            "repo": self.at.repo,
        })
    }
}

impl Section {
    fn json(&self, now: Instant) -> Value {
        let mut v = self.work.json(self.id, self.ended.unwrap_or(now));
        v["ended"] = json!(self.ended.is_some());
        v
    }
}

impl Entry {
    /// A stage that goes on may still turn out too short to be kept.
    fn shows(&self, now: Instant) -> bool {
        match self.what {
            What::Stage {
                stage, took: None, ..
            } => now.saturating_duration_since(self.at) >= least(stage),
            _ => true,
        }
    }

    /// `from` is when its run began.
    fn json(&self, from: Instant) -> Value {
        let mut v = match &self.what {
            What::Begin => json!({ "kind": "begin" }),
            What::Step(name) => json!({ "kind": "step", "name": name }),
            What::Stage { stage, about, took } => json!({
                "kind": "stage",
                "name": stage.name(),
                "about": about,
                "took_ms": took.map(ms),
            }),
            What::End => json!({ "kind": "end" }),
        };
        v["ms"] = json!(ms(self.at.saturating_duration_since(from)));
        v["section"] = json!(self.section);
        v
    }
}

impl Run {
    /// Entries are in the order they began. One told late goes to its place.
    fn push(&mut self, at: Instant, section: Option<u64>, what: What) -> u64 {
        self.next_entry += 1;
        let id = self.next_entry;
        let place = self.entries.iter().rposition(|e| e.at <= at);
        let entry = Entry {
            id,
            at,
            section,
            what,
        };
        self.entries.insert(place.map_or(0, |i| i + 1), entry);
        self.trim();
        id
    }

    /// Lets go of the oldest entry past [`ENTRIES`]. A stage that goes on
    /// neither counts nor goes: most turn out too short to be kept.
    fn trim(&mut self) {
        let settled = |e: &Entry| !matches!(e.what, What::Stage { took: None, .. });
        if self.entries.iter().filter(|e| settled(e)).count() > ENTRIES
            && let Some(oldest) = self.entries.iter().position(settled)
        {
            self.entries.remove(oldest);
            self.dropped += 1;
        }
    }

    /// The stage of the entry `id` took so long. `None` takes the entry out.
    fn settle(&mut self, id: u64, time: Option<Duration>) {
        let Some(i) = self.entries.iter().rposition(|e| e.id == id) else {
            return;
        };
        if time.is_none() {
            self.entries.remove(i);
        } else if let What::Stage { took, .. } = &mut self.entries[i].what {
            *took = time;
            self.trim();
        }
    }

    fn add_section(&mut self, id: u64, work: &Activity) {
        if self.sections.len() >= SECTIONS
            && let Some(i) = self.sections.iter().position(|s| s.ended.is_some())
            && let Some(old) = self.sections.remove(i)
        {
            let before = self.entries.len();
            self.entries.retain(|e| e.section != Some(old.id));
            self.dropped += (before - self.entries.len()) as u64;
        }
        self.sections.push_back(Section {
            id,
            work: work.clone(),
            thread: thread::current().id(),
            ended: None,
        });
        self.push(Instant::now(), Some(id), What::Begin);
    }

    fn fail(&mut self, at: Subject, e: &StrataError) {
        self.failed = true;
        let reason = e.detail.as_ref().and_then(|d| d["reason"].as_str());
        self.error = Some(Failure {
            code: e.code,
            reason: reason.map(str::to_owned),
            message: e.message.chars().take(MESSAGE).collect(),
            at,
        });
    }

    /// The section that this thread works for: the only open one, or of
    /// several the newest that it began. A helper thread began none.
    fn section_here(&self) -> Option<u64> {
        let here = thread::current().id();
        let open: Vec<&Section> = self.sections.iter().filter(|s| s.ended.is_none()).collect();
        let section = match open[..] {
            [only] => Some(only),
            _ => open.into_iter().rfind(|s| s.thread == here),
        };
        section.map(|s| s.id)
    }

    fn json(&self, now: Instant) -> Value {
        let now = self.ended.unwrap_or(now);
        let sections = self.sections.iter().map(|s| s.json(now));
        let shown = self.entries.iter().filter(|e| e.shows(now));
        let entries = shown.map(|e| e.json(self.from));
        json!({
            "id": self.id,
            "method": self.method,
            "origin": self.origin,
            "session": self.about.session,
            "repo": self.about.repo,
            "started": serde_rfc3339::format(&self.started).ok(),
            "elapsed_ms": ms(now.saturating_duration_since(self.from)),
            "state": match (self.ended, self.failed) {
                (None, _) => "running",
                (Some(_), false) => "done",
                (Some(_), true) => "failed",
            },
            "error": self.error.as_ref().map(Failure::json),
            "sections": sections.collect::<Vec<_>>(),
            "entries": entries.collect::<Vec<_>>(),
            "dropped": self.dropped,
        })
    }
}

/// Oldest first, the ones without a section included.
#[derive(Default)]
struct Runs {
    last: u64,
    list: Vec<Run>,
}

impl Runs {
    /// The id is of the wall clock's milliseconds, so that a window that
    /// remembers a run takes no other for it after the daemon has restarted.
    fn add(&mut self, method: &str, origin: Origin, about: Subject, alone: bool) -> &mut Run {
        let started = SystemTime::now();
        let clock = started.duration_since(SystemTime::UNIX_EPOCH);
        self.last = clock.map_or(0, ms).max(self.last + 1);
        self.list.push_mut(Run {
            id: self.last,
            method: method.to_owned(),
            origin,
            about,
            started,
            from: Instant::now(),
            alone,
            error: None,
            failed: false,
            ended: None,
            sections: VecDeque::new(),
            entries: VecDeque::new(),
            next_entry: 0,
            dropped: 0,
        })
    }

    fn run(&mut self, id: u64) -> Option<&mut Run> {
        self.list.iter_mut().find(|r| r.id == id)
    }

    /// The run with the open section `id`, and where that is in it.
    fn section(&mut self, id: u64) -> Option<(&mut Run, usize)> {
        self.list.iter_mut().rev().find_map(|r| {
            let i = r.sections.iter().rposition(|s| s.id == id)?;
            Some((r, i))
        })
    }

    /// The run `id` ends, and past [`KEPT`] ended ones of its origin the one
    /// that ended first goes.
    fn end(&mut self, id: u64) {
        let Some(run) = self.run(id) else { return };
        run.ended = Some(Instant::now());
        run.failed |= thread::panicking();
        let origin = run.origin;
        let over = |r: &&Run| r.origin == origin && r.ended.is_some();
        if self.list.iter().filter(over).count() > KEPT {
            let first = self.list.iter().filter(over).min_by_key(|r| r.ended);
            let first = first.map(|r| r.id);
            self.list.retain(|r| Some(r.id) != first);
        }
    }
}

/// The runs that go on and the last ones that ended.
#[derive(Default)]
pub struct RunLog {
    runs: Mutex<Runs>,
}

impl RunLog {
    fn lock(&self) -> MutexGuard<'_, Runs> {
        self.runs.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `method` begins, a request that is about `about` or a background pass.
    pub(crate) fn open(self: &Arc<Self>, method: &str, about: Option<Subject>) -> OpenRun {
        let origin = match about {
            Some(_) => Origin::Request,
            None => Origin::Background,
        };
        let about = about.unwrap_or_default();
        OpenRun {
            id: self.lock().add(method, origin, about, false).id,
            log: self.clone(),
        }
    }

    /// The activity `id` begins: a section of the operation its thread works
    /// for. One outside any operation is a run of its own. The old-tree checks
    /// go on all the time and are left out.
    pub(crate) fn begin(&self, id: u64, work: &Activity) {
        if matches!(work.kind, Kind::OldTreeCheck { .. }) {
            return;
        }
        let found = locks::request_subject();
        let mut runs = self.lock();
        let run = match work.operation.and_then(|run| runs.run(run)) {
            Some(run) => run,
            None => {
                let about = Subject {
                    session: work.session.clone(),
                    repo: work.repo.clone(),
                };
                runs.add(work.kind.name(), work.origin, about, true)
            }
        };
        run.about = found.or(std::mem::take(&mut run.about));
        run.add_section(id, work);
    }

    /// The activity `id` is `work` now.
    pub(crate) fn change(&self, id: u64, work: &Activity) {
        let mut runs = self.lock();
        let Some((run, i)) = runs.section(id) else {
            return;
        };
        let before = std::mem::replace(&mut run.sections[i].work, work.clone());
        if let Some(step) = work.kind.step()
            && before.kind.step() != Some(step)
        {
            run.push(Instant::now(), Some(id), What::Step(step.to_owned()));
        }
    }

    /// The activity `id` ends with `e`, and with it a run that is nothing else.
    /// What came of an operation, its caller says ([`OpenRun::failed`]).
    pub(crate) fn failed(&self, id: u64, e: &StrataError) {
        let mut runs = self.lock();
        if let Some((run, _)) = runs.section(id)
            && run.alone
        {
            run.fail(Subject::default(), e);
        }
    }

    /// The activity `id` ended.
    pub(crate) fn end(&self, id: u64) {
        let mut runs = self.lock();
        let Some((run, i)) = runs.section(id) else {
            return;
        };
        let now = Instant::now();
        run.sections[i].ended = Some(now);
        run.push(now, Some(id), What::End);
        if run.alone {
            let run = run.id;
            runs.end(run);
        }
    }

    /// The runs with a section, those that go on first, then the newest.
    pub fn json(&self) -> Value {
        let mut runs: Vec<Run> = {
            let runs = self.lock();
            let listed = runs.list.iter().filter(|r| !r.sections.is_empty());
            listed.cloned().collect()
        };
        runs.sort_by_key(|r| (r.ended.is_some(), Reverse(r.id)));
        let now = Instant::now();
        Value::Array(runs.iter().map(|r| r.json(now)).collect())
    }
}

/// One operation, until this is dropped, also during unwinding.
pub(crate) struct OpenRun {
    log: Arc<RunLog>,
    id: u64,
}

impl OpenRun {
    /// What tells the run of its stages, for the operation's `StageTimes`.
    pub(crate) fn watch(&self) -> Arc<dyn Watch> {
        Arc::new(Stages {
            log: self.log.clone(),
            run: self.id,
        })
    }

    /// The request is answered with `e`, or a pass failed `at` that piece of
    /// its work.
    pub(crate) fn failed(&self, at: Subject, e: &StrataError) {
        if let Some(run) = self.log.lock().run(self.id) {
            run.fail(at, e);
        }
    }
}

impl Drop for OpenRun {
    fn drop(&mut self) {
        let found = locks::request_subject();
        let mut runs = self.log.lock();
        let Some(run) = runs.run(self.id) else { return };
        if run.sections.is_empty() {
            runs.list.retain(|r| r.id != self.id);
            return;
        }
        run.about = found.or(std::mem::take(&mut run.about));
        if thread::panicking()
            && run.origin == Origin::Request
            && let Some(e) = handlers::panicked(&run.method)
        {
            run.fail(Subject::default(), &e);
        }
        runs.end(self.id);
    }
}

/// Puts the stages of one run into its entries.
struct Stages {
    log: Arc<RunLog>,
    run: u64,
}

impl Watch for Stages {
    fn operation(&self) -> u64 {
        self.run
    }

    fn begin(&self, stage: Stage, about: Option<&str>) -> Option<u64> {
        if !live(stage) {
            return None;
        }
        let mut runs = self.log.lock();
        let run = runs.run(self.run)?;
        let what = What::Stage {
            stage,
            about: about.map(str::to_owned),
            took: None,
        };
        Some(run.push(Instant::now(), run.section_here(), what))
    }

    fn end(&self, begun: Option<u64>, stage: Stage, about: Option<&str>, took: Duration) {
        let long = took >= least(stage);
        if begun.is_none() && (live(stage) || !long) {
            return;
        }
        let mut runs = self.log.lock();
        let Some(run) = runs.run(self.run) else {
            return;
        };
        if let Some(id) = begun {
            run.settle(id, long.then_some(took));
        } else {
            let now = Instant::now();
            let from = now.checked_sub(took).unwrap_or(now);
            let what = What::Stage {
                stage,
                about: about.map(str::to_owned),
                took: Some(took),
            };
            run.push(from, run.section_here(), what);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/runs.rs"]
mod tests;
