//! The `compare` RPC (daemon.md, "Comparing forks"): what every fork of a
//! session did since it was made, and how its checks come out.
//!
//! Each fork is captured once, under its own queue. Everything after that is
//! read from the captures, so a fork can be worked on while its checks run,
//! and an answer never mixes two moments.
//!
//! The forks of one snapshot began as the same state. That state is checked
//! like each of them, one after the other in the same directory and beside the
//! same siblings. So a check that already failed at the start is told from one
//! that a fork broke, and what is different between two runs is the forks.

use std::collections::{BTreeMap, BTreeSet};
use std::iter::once;
use std::sync::{Arc, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};
use strata_publish::siblings::Supply;
use strata_publish::{Bench, CheckRun, ready_siblings};
use strata_session::{RepoWork, SnapshotAsk, WorkState, WorkedFile};
use strata_store::{ForkRecord, ForkState, Lifecycle, ReleaseReason, SnapshotRecord};
use strata_types::{
    Code, DepsDrift, DepsSetId, RepoName, RepoPath, SessionId, Snapshot, SnapshotId, SnapshotRepo,
    StrataError,
};

use crate::drain::{Write, shutting_down};
use crate::handlers::{Server, repo_cfg, writing};
use crate::merge::cut;
use crate::rpc::CompareParams;
use crate::snapshot::{guarded, left_out_message, named, take};
use crate::startup::{Core, Daemon};
use crate::{Result, locks};

/// How long a capture lives when nobody gets to release it.
const KEEP: Duration = Duration::from_secs(24 * 3600);
/// How long the release of a capture waits for a fork that is busy. Past it
/// the next sweep finishes the release.
const RELEASE_WAIT: Duration = Duration::from_secs(5);
/// How long one line of `checks` may take.
const CHECK_LIMIT: Duration = Duration::from_secs(15 * 60);

pub(crate) fn compare(s: &Server<'_, '_>, p: &CompareParams) -> Result<Value> {
    let core = s.core();
    let forks = live_forks(core, &p.parent)?;
    let asked = !p.no_checks;
    let _turn = asked.then(|| turn(s.d)).transpose()?;
    let stop = Stop {
        core,
        request: locks::retain_request_write(),
    };
    writing();
    let mut held = Held {
        d: s.d,
        taken: Vec::new(),
    };
    let mut groups: Vec<Group> = Vec::new();
    let mut not_compared = Vec::new();
    for (fork, ticket) in forks {
        stop.heed()?;
        let session = fork.session.clone();
        match Candidate::read(s, fork, ticket, &mut held) {
            Ok(c) => match groups.iter_mut().find(|g| g.snapshot == c.fork.snapshot) {
                Some(group) => group.forks.push(c),
                None => groups.push(Group {
                    snapshot: c.fork.snapshot.clone(),
                    forks: vec![c],
                }),
            },
            Err(_) if stop.asked() => return Err(stop.error()),
            Err(e) => not_compared.push(json!({ "session": session, "error": e })),
        }
    }
    let told = groups.iter().map(|g| g.told(s, asked, &stop));
    let told: Vec<Value> = told.collect::<Result<_>>()?;
    Ok(json!({
        "parent": p.parent,
        "groups": told,
        "not_compared": not_compared,
        "next": next(core, &p.parent)?,
    }))
}

/// The forks of `parent` that are not removed, oldest first, with their
/// tickets.
fn live_forks(core: &Core, parent: &SessionId) -> Result<Vec<(ForkRecord, Option<String>)>> {
    let mut live = Vec::new();
    for fork in core.store.forks_of(parent)? {
        let session = core.store.session(&fork.session)?;
        if let Some(session) = session.filter(|s| s.lifecycle != Lifecycle::Removed) {
            live.push((fork, session.manifest.ticket));
        }
    }
    if !live.is_empty() {
        return Ok(live);
    }
    let detail = json!({ "session": parent });
    if core.store.session(parent)?.is_none() {
        let message = format!("no session {parent}");
        return Err(StrataError::new(Code::NoSuchSession, message).with_detail(detail));
    }
    let message = format!("session {parent} has no forks to compare");
    Err(
        StrataError::new(Code::InvalidInput, message).with_detail(json!({
            "reason": "no_forks",
            "session": parent,
            "fix": format!("git-strata snapshot create --session {parent}, then git-strata fork --snapshot <ID> --ticket <NAME> for each attempt"),
        })),
    )
}

/// Two comparisons at once would share a directory, and spoil each other's
/// timings.
fn turn<'d>(d: &'d Daemon<'_>) -> Result<MutexGuard<'d, ()>> {
    match d.comparing.try_lock() {
        Ok(turn) => Ok(turn),
        Err(TryLockError::Poisoned(turn)) => Ok(turn.into_inner()),
        Err(TryLockError::WouldBlock) => {
            let message = "another comparison is running its checks; try again once it is done, or compare without checks";
            Err(StrataError::new(Code::Busy, message)
                .with_detail(json!({ "reason": "compare_running", "retry_safe": true })))
        }
    }
}

fn next(core: &Core, parent: &SessionId) -> Result<String> {
    let open = core.store.session(parent)?;
    let open = open.is_some_and(|s| s.lifecycle == Lifecycle::Active);
    Ok(if open {
        format!(
            "pick one, then: git-strata merge --from <SESSION> --into {parent} --dry-run; the others stay as they are"
        )
    } else {
        format!(
            "session {parent} is closed, so none of its forks can be merged into it; they stay as they are"
        )
    })
}

/// When the comparison ends early: nobody waits for the answer any more, or
/// the daemon is closing.
struct Stop<'c> {
    core: &'c Core,
    request: Option<Arc<Write>>,
}

impl Stop<'_> {
    fn asked(&self) -> bool {
        self.core.locks.is_shut_down() || self.request.as_ref().is_some_and(|r| r.client_gone())
    }

    fn error(&self) -> StrataError {
        if self.core.locks.is_shut_down() {
            return shutting_down();
        }
        StrataError::new(Code::Busy, "the client of this comparison is gone")
            .with_detail(json!({ "reason": "client_gone" }))
    }

    fn heed(&self) -> Result<()> {
        if self.asked() {
            Err(self.error())
        } else {
            Ok(())
        }
    }
}

/// The captures of one comparison. They go with it, however it ends.
struct Held<'d, 'a> {
    d: &'d Daemon<'a>,
    taken: Vec<(SessionId, SnapshotId)>,
}

impl Drop for Held<'_, '_> {
    fn drop(&mut self) {
        let core = self.d.core;
        for (session, id) in self.taken.drain(..) {
            let until = Instant::now() + RELEASE_WAIT;
            let release = || {
                self.d
                    .sessions
                    .release_snapshot(&id, ReleaseReason::Dropped)
            };
            let released = guarded(|| core.locks.with_sessions_until(&[session], until, release));
            if released.is_err() {
                // The sweep goes on with a release that has begun.
                let _ = guarded(|| core.store.begin_release(&id, ReleaseReason::Dropped));
            }
        }
    }
}

// ---- one fork --------------------------------------------------------------

/// A fork as it was captured.
struct Candidate {
    fork: ForkRecord,
    ticket: Option<String>,
    /// What the capture says of each repo.
    captured: Snapshot,
    start: WorkState,
    now: WorkState,
    work: BTreeMap<RepoName, RepoWork>,
}

impl Candidate {
    fn read(
        s: &Server<'_, '_>,
        fork: ForkRecord,
        ticket: Option<String>,
        held: &mut Held<'_, '_>,
    ) -> Result<Candidate> {
        let id = &fork.session;
        if fork.state != ForkState::Ready {
            let message = format!("fork {id} was not finished when it was compared");
            return Err(StrataError::new(Code::InvalidInput, message)
                .with_detail(json!({ "reason": "fork_state", "session": id })));
        }
        let ask = SnapshotAsk {
            session: id.clone(),
            strict: false,
            note: Some(format!("comparing the forks of {}", fork.parent)),
            keep: KEEP,
        };
        let locks = &s.core().locks;
        let until = Instant::now() + locks.wait();
        let taken = locks.with_sessions_until(std::slice::from_ref(id), until, || {
            take(s.d, s.trackers, &ask)
        })?;
        held.taken.push((id.clone(), taken.request.id.clone()));
        let sessions = s.sessions();
        let start = sessions.fork_start(&fork)?;
        let now = sessions.fork_now(&start, &taken)?;
        let work = sessions.work_since(&start, &now.state)?;
        let mut captured = captured(taken)?;
        for (repo, changed) in now.hidden {
            if let Some(at) = captured.repos.get_mut(&repo) {
                at.uncaptured.push(changed);
            }
        }
        Ok(Candidate {
            fork,
            ticket,
            captured,
            start,
            now: now.state,
            work,
        })
    }

    /// Whether the base of `repo` has another dependency set than at the start.
    fn base_deps_differ(&self, repo: &RepoName) -> bool {
        let (was, is) = (self.start.get(repo), self.now.get(repo));
        was.map(|at| &at.base.deps) != is.map(|at| &at.base.deps)
    }

    /// Whether a check of `repo` can come out otherwise than at the start.
    fn differs_in(&self, repo: &RepoName) -> bool {
        let files = self.work.get(repo).is_some_and(|w| !w.files.is_empty());
        files || self.base_deps_differ(repo)
    }

    /// The repos whose checks have to run: they, or what the checks find
    /// beside them, differ from the start.
    fn due(&self, core: &Core) -> Result<BTreeSet<RepoName>> {
        let mut due = BTreeSet::new();
        for (repo, _) in self.now.iter().filter(|(_, at)| at.tracked) {
            let cfg = repo_cfg(core, repo)?;
            let looks_at = once(repo).chain(&cfg.check_siblings);
            if !cfg.checks.is_empty() && looks_at.into_iter().any(|r| self.differs_in(r)) {
                due.insert(repo.clone());
            }
        }
        Ok(due)
    }

    /// Why the results of this fork cannot be held against those of another.
    /// What was put together for the checks decides, as far as any ran.
    fn differs(&self, core: &Core, start: &Ran, now: &Ran) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        let mut tell = |reason: &str, repo: &RepoName, message: String| {
            found.push(json!({ "reason": reason, "repo": repo, "message": message }));
        };
        for (repo, at) in &self.captured.repos {
            let inputs = self.work.get(repo).map(|w| w.install_inputs.as_slice());
            let inputs = inputs.unwrap_or_default();
            let placed = now.deps.get(repo);
            let other = match start.deps.get(repo).zip(placed) {
                Some((was, is)) => was != is,
                None => !inputs.is_empty() || self.base_deps_differ(repo),
            };
            if other {
                let message = if inputs.is_empty() {
                    format!("{repo}: has another dependency set than the start")
                } else {
                    let list = named(inputs, inputs.len() as u64);
                    format!("{repo}: installs from other files than the start: {list}")
                };
                tell("other_deps", repo, message);
            }
            let sealed = match placed {
                Some(set) => set.is_some(),
                None => sealed(core, repo, at)?,
            };
            if !sealed {
                let session = &self.fork.session;
                let message = format!(
                    "{repo}: no dependency set is sealed for its install inputs; git-strata deps propose --session {session} --repo {repo} --switch installs one"
                );
                tell("deps_not_sealed", repo, message);
            }
            for left in &at.uncaptured {
                let message = left_out_message(repo, left, "the comparison");
                tell("left_out", repo, message);
            }
            if let Some(Checks::Skipped {
                reason, message, ..
            }) = now.checks.get(repo)
                && reason != DEPS_NOT_SEALED
            {
                tell("checks_skipped", repo, format!("{repo}: {message}"));
            }
        }
        Ok(found)
    }

    fn told(&self, core: &Core, start: &Ran, now: &Ran) -> Result<Value> {
        let differs = self.differs(core, start, now)?;
        let repos = self.captured.repos.iter();
        // An untracked sibling is never changed, unless somebody did it by hand.
        let repos = repos.filter(|(_, at)| at.tracked || !at.uncaptured.is_empty());
        let repos = repos.map(|(repo, at)| {
            let row = self.row(repo, at, now.checks.get(repo));
            (repo.to_string(), row)
        });
        Ok(json!({
            "session": self.fork.session,
            "ticket": self.ticket,
            "comparable": differs.is_empty(),
            "differs": differs,
            "repos": Value::Object(repos.collect()),
        }))
    }

    fn row(&self, repo: &RepoName, at: &SnapshotRepo, checks: Option<&Checks>) -> Value {
        let work = self.work.get(repo);
        let mut files = work.map(|w| w.files.clone()).unwrap_or_default();
        let sum = |of: fn(&WorkedFile) -> Option<u64>| files.iter().filter_map(of).sum::<u64>();
        let totals = json!({
            "files": files.len(),
            "added": sum(|f| f.added),
            "removed": sum(|f| f.removed),
            "uncounted": files.iter().filter(|f| f.added.is_none()).count(),
        });
        let mut inputs = work.map(|w| w.install_inputs.clone()).unwrap_or_default();
        let mut omitted = Map::new();
        cut(&mut files, "files", &mut omitted);
        cut(&mut inputs, "install_inputs", &mut omitted);
        let mut row = json!({
            "totals": totals,
            "files": files,
            "install_inputs": inputs,
            "packages": work.and_then(|w| w.packages.as_ref()),
            "left_out": at.uncaptured,
            "deps": { "set": at.base.deps, "drift": at.deps.drift() },
            "checks": checks,
        });
        if !omitted.is_empty() {
            row["omitted"] = Value::Object(omitted);
        }
        row
    }
}

fn captured(taken: SnapshotRecord) -> Result<Snapshot> {
    let id = &taken.request.id;
    let missing = || {
        StrataError::new(Code::Corrupt, format!("capture {id} has no manifest"))
            .with_detail(json!({ "reason": "snapshot_manifest", "snapshot": id }))
    };
    taken.manifest.ok_or_else(missing)
}

/// Whether the dependencies `at` asks for are in the store.
fn sealed(core: &Core, repo: &RepoName, at: &SnapshotRepo) -> Result<bool> {
    if !at.deps.drift().contains(&DepsDrift::Inputs) {
        return Ok(true);
    }
    let Some(set) = &at.deps.found.set else {
        return Ok(false);
    };
    Ok(strata_deps::find_set(&core.store, repo, set)?.is_some())
}

// ---- the checks ------------------------------------------------------------

const DEPS_NOT_SEALED: &str = "deps_not_sealed";

/// What came of the checks of one repo in one state.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Checks {
    /// The repo configures none.
    None,
    /// The caller did not want them.
    NotAsked,
    /// Nothing they look at differs from the start. For the start: in any fork.
    NotNeeded,
    Ran {
        passed: bool,
        seconds: f64,
        cpu_seconds: f64,
        runs: Vec<CheckRun>,
    },
    Skipped {
        reason: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<StrataError>,
    },
}

impl Checks {
    fn ran(runs: Vec<CheckRun>) -> Checks {
        Checks::Ran {
            passed: runs.iter().all(|r| r.passed),
            seconds: runs.iter().map(|r| r.seconds).sum(),
            cpu_seconds: runs.iter().map(|r| r.cpu_seconds).sum(),
            runs,
        }
    }

    fn skipped(e: &StrataError) -> Checks {
        let reason = e.detail.as_ref().and_then(|d| d["reason"].as_str());
        Checks::Skipped {
            reason: reason.unwrap_or(e.code.as_str()).to_owned(),
            message: format!("the checks could not run: {}", e.message),
            error: Some(e.clone()),
        }
    }
}

/// What came of one state.
#[derive(Default)]
struct Ran {
    checks: BTreeMap<RepoName, Checks>,
    /// The dependency set each repo had when a check ran, `None` when none is
    /// sealed for its install inputs. Empty when nothing was put together.
    deps: BTreeMap<RepoName, Option<DepsSetId>>,
}

/// What all states of a group are put together with, so that only they differ.
struct Common {
    /// The paths that any of them changes, for each repo.
    changed: BTreeMap<RepoName, BTreeSet<RepoPath>>,
    /// The siblings that no state has, for each repo whose checks are due.
    siblings: BTreeMap<RepoName, Result<Vec<Supply>>>,
}

/// The forks of one snapshot.
struct Group {
    snapshot: SnapshotId,
    forks: Vec<Candidate>,
}

impl Group {
    /// The state all of them began as.
    fn start(&self) -> &WorkState {
        &self.forks[0].start
    }

    fn told(&self, s: &Server<'_, '_>, asked: bool, stop: &Stop<'_>) -> Result<Value> {
        let core = s.core();
        let due = self.forks.iter().map(|c| {
            if asked {
                c.due(core)
            } else {
                Ok(BTreeSet::new())
            }
        });
        let due: Vec<BTreeSet<RepoName>> = due.collect::<Result<_>>()?;
        let any: BTreeSet<RepoName> = due.iter().flatten().cloned().collect();
        let common = self.common(s, &any);
        let run = |state: &WorkState, due: &BTreeSet<RepoName>| {
            checks(s, state, asked.then_some(due), &common, stop)
        };
        let before = run(self.start(), &any)?;
        let mut forks = Vec::new();
        for (fork, due) in self.forks.iter().zip(&due) {
            forks.push(fork.told(core, &before, &run(&fork.now, due)?)?);
        }
        let start = self.start().iter().filter(|(_, at)| at.tracked);
        let start = start.map(|(repo, at)| {
            let checks = before.checks.get(repo);
            let row = json!({ "head": at.head, "deps": at.base.deps, "checks": checks });
            (repo.to_string(), row)
        });
        Ok(json!({
            "snapshot": self.snapshot,
            "start": { "repos": Value::Object(start.collect()) },
            "forks": forks,
        }))
    }

    /// Found once, so that every state gets the same. All of them have the
    /// same repos.
    fn common(&self, s: &Server<'_, '_>, due: &BTreeSet<RepoName>) -> Common {
        let mut changed: BTreeMap<RepoName, BTreeSet<RepoPath>> = BTreeMap::new();
        let states = self.forks.iter().map(|c| &c.now);
        for (repo, at) in once(self.start()).chain(states).flatten() {
            let paths = at.changes.states().into_keys().cloned();
            changed.entry(repo.clone()).or_default().extend(paths);
        }
        let siblings = due.iter().map(|repo| {
            let ready = |ctx: &strata_publish::Ctx| ready_siblings(ctx, self.start());
            (repo.clone(), s.with_publish_ctx(repo, ready))
        });
        Common {
            siblings: siblings.collect(),
            changed,
        }
    }
}

/// What there is to say about the checks of every tracked repo of `state`, once
/// those of `due` ran. `None`: nobody asked for any.
fn checks(
    s: &Server<'_, '_>,
    state: &WorkState,
    due: Option<&BTreeSet<RepoName>>,
    common: &Common,
    stop: &Stop<'_>,
) -> Result<Ran> {
    let mut ran = Ran::default();
    for (repo, _) in state.iter().filter(|(_, at)| at.tracked) {
        stop.heed()?;
        let configured = &repo_cfg(s.core(), repo)?.checks;
        let checks = match due {
            _ if configured.is_empty() => Checks::None,
            None => Checks::NotAsked,
            Some(due) if !due.contains(repo) => Checks::NotNeeded,
            Some(_) => match run(s, state, repo, common, stop, &mut ran.deps) {
                Ok(checks) => checks,
                Err(_) if stop.asked() => return Err(stop.error()),
                // The next repo, and the next state, get their own chance.
                Err(e) => Checks::skipped(&e),
            },
        };
        ran.checks.insert(repo.clone(), checks);
    }
    Ok(ran)
}

/// Put `state` together and run the checks of `repo` in it. All its repos are
/// there, as they are for a publish, so a check finds one that the
/// configuration does not name too.
fn run(
    s: &Server<'_, '_>,
    state: &WorkState,
    repo: &RepoName,
    common: &Common,
    stop: &Stop<'_>,
    deps: &mut BTreeMap<RepoName, Option<DepsSetId>>,
) -> Result<Checks> {
    let core = s.core();
    let siblings = common.siblings[repo].clone()?;
    let bench = Bench::open(&core.config.paths.root)?;
    for (other, at) in state {
        let changed = &common.changed[other];
        let place = |ctx: &strata_publish::Ctx| bench.place(ctx, at, changed);
        deps.insert(other.clone(), s.with_publish_ctx(other, place)?);
        stop.heed()?;
    }
    bench.supply(&siblings)?;
    let needs = once(repo).chain(&repo_cfg(core, repo)?.check_siblings);
    let bare = needs.filter(|r| deps.get(*r).is_some_and(Option::is_none));
    let bare: Vec<&str> = bare.map(|r| r.as_str()).collect();
    if !bare.is_empty() {
        return Ok(Checks::Skipped {
            reason: DEPS_NOT_SEALED.into(),
            message: format!(
                "no dependency set is sealed for the install inputs of {}",
                bare.join(", ")
            ),
            error: None,
        });
    }
    let check = |ctx: &strata_publish::Ctx| bench.check(ctx, CHECK_LIMIT, &|| stop.asked());
    let runs = s.with_publish_ctx(repo, check)?;
    Ok(Checks::ran(runs.ok_or_else(|| stop.error())?))
}
