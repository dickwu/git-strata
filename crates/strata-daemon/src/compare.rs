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
use strata_publish::siblings::{self, Prepared, Supply};
use strata_publish::{Bench, CheckRun};
use strata_session::{RepoWork, SnapshotAsk, WorkState};
use strata_store::{ForkRecord, ForkState, Lifecycle, ReleaseReason, SnapshotRecord};
use strata_types::{
    Code, DepsDrift, RepoName, SessionId, Snapshot, SnapshotId, SnapshotRepo, StrataError,
};

use crate::drain::{Write, shutting_down};
use crate::handlers::{Server, git_of, repo_cfg, writing};
use crate::merge::cut;
use crate::rpc::CompareParams;
use crate::snapshot::{guarded, left_out, named, take};
use crate::startup::{Core, Daemon};
use crate::{Result, locks};

/// How long a capture lives when nobody gets to release it.
const KEEP: Duration = Duration::from_secs(24 * 3600);
/// How long the release of a capture waits for a fork that is busy. Past it
/// the capture goes once it expires.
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
        let locks = &self.d.core.locks;
        for (session, id) in self.taken.drain(..) {
            let until = Instant::now() + RELEASE_WAIT;
            let release = || {
                self.d
                    .sessions
                    .release_snapshot(&id, ReleaseReason::Dropped)
            };
            let _ = guarded(|| locks.with_sessions_until(&[session], until, release));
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
        let now = sessions.snapshot_state(&taken)?;
        let work = sessions.work_since(&start, &now)?;
        let captured = captured(taken)?;
        Ok(Candidate {
            fork,
            ticket,
            captured,
            start,
            now,
            work,
        })
    }

    /// Whether a check of `repo` can come out otherwise than at the start.
    fn differs_in(&self, repo: &RepoName) -> bool {
        let deps = |state: &WorkState| state.get(repo).map(|at| at.base.deps.clone());
        let files = self.work.get(repo).is_some_and(|w| !w.files.is_empty());
        files || deps(&self.start) != deps(&self.now)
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
    fn differs(&self, core: &Core, checks: &BTreeMap<RepoName, Checks>) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        let mut tell = |reason: &str, repo: &RepoName, message: String| {
            found.push(json!({ "reason": reason, "repo": repo, "message": message }));
        };
        for (repo, at) in &self.captured.repos {
            let inputs = self.work.get(repo).map(|w| w.install_inputs.as_slice());
            let inputs = inputs.unwrap_or_default();
            if !inputs.is_empty() {
                let list = named(inputs, inputs.len() as u64);
                let message = format!("{repo}: installs from other files than the start: {list}");
                tell("other_deps", repo, message);
            } else if self.now[repo].base.deps != self.start[repo].base.deps {
                let message = format!("{repo}: has another dependency set than the start");
                tell("other_deps", repo, message);
            }
            if !sealed(core, repo, at)? {
                let session = &self.fork.session;
                let message = format!(
                    "{repo}: no dependency set is sealed for its install inputs; git-strata deps propose --session {session} --repo {repo} --switch installs one"
                );
                tell("deps_not_sealed", repo, message);
            }
            for left in left_out(repo, &at.uncaptured, "the comparison") {
                let message = left["message"].as_str().unwrap_or_default();
                tell("left_out", repo, message.to_owned());
            }
            if let Some(Checks::Skipped {
                reason, message, ..
            }) = checks.get(repo)
                && reason != DEPS_NOT_SEALED
            {
                tell("checks_skipped", repo, format!("{repo}: {message}"));
            }
        }
        Ok(found)
    }

    fn told(&self, core: &Core, checks: &BTreeMap<RepoName, Checks>) -> Result<Value> {
        let differs = self.differs(core, checks)?;
        let repos = self.captured.repos.iter();
        // An untracked sibling is never changed, unless somebody did it by hand.
        let repos = repos.filter(|(_, at)| at.tracked || !at.uncaptured.is_empty());
        let repos = repos.map(|(repo, at)| {
            let row = self.row(repo, at, checks.get(repo));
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
        let sum = |of: &dyn Fn(&_) -> Option<u64>| files.iter().filter_map(of).sum::<u64>();
        let totals = json!({
            "files": files.len(),
            "added": sum(&|f: &strata_session::WorkedFile| f.added),
            "removed": sum(&|f: &strata_session::WorkedFile| f.removed),
            "uncounted": files.iter().filter(|f| f.added.is_none()).count(),
        });
        let mut omitted = Map::new();
        cut(&mut files, "files", &mut omitted);
        let mut row = json!({
            "totals": totals,
            "files": files,
            "install_inputs": work.map(|w| w.install_inputs.as_slice()).unwrap_or_default(),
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

    /// Any of them: they have the same repos, on the same commits.
    fn layout(&self) -> &SessionId {
        &self.forks[0].fork.session
    }

    fn told(&self, s: &Server<'_, '_>, asked: bool, stop: &Stop<'_>) -> Result<Value> {
        let core = s.core();
        let due = self.forks.iter().map(|c| c.due(core));
        let due: Vec<BTreeSet<RepoName>> = due.collect::<Result<_>>()?;
        let any: BTreeSet<RepoName> = due.iter().flatten().cloned().collect();
        let siblings = if asked {
            self.siblings(s, &any)
        } else {
            BTreeMap::new()
        };
        let run = |state: &WorkState, due: &BTreeSet<RepoName>| {
            self.checks(s, state, due, &siblings, asked, stop)
        };
        let before = run(self.start(), &any)?;
        let mut forks = Vec::new();
        for (fork, due) in self.forks.iter().zip(&due) {
            forks.push(fork.told(core, &run(&fork.now, due)?)?);
        }
        let start = self.start().iter().filter(|(_, at)| at.tracked);
        let start = start.map(|(repo, at)| {
            let row = json!({ "head": at.head, "deps": at.base.deps, "checks": before.get(repo) });
            (repo.to_string(), row)
        });
        Ok(json!({
            "snapshot": self.snapshot,
            "start": { "repos": Value::Object(start.collect()) },
            "forks": forks,
        }))
    }

    /// The siblings a publish would give the checks, when the forks do not
    /// have them. Prepared once, so that every state gets the same.
    fn siblings(
        &self,
        s: &Server<'_, '_>,
        due: &BTreeSet<RepoName>,
    ) -> BTreeMap<RepoName, Result<Prepared>> {
        let each = due.iter().map(|repo| {
            let prepare = |ctx: &strata_publish::Ctx| siblings::prepare(ctx, Some(self.layout()));
            (repo.clone(), s.with_publish_ctx(repo, prepare))
        });
        each.collect()
    }

    /// What there is to say about the checks of every tracked repo of `state`,
    /// once those of `due` ran.
    fn checks(
        &self,
        s: &Server<'_, '_>,
        state: &WorkState,
        due: &BTreeSet<RepoName>,
        siblings: &BTreeMap<RepoName, Result<Prepared>>,
        asked: bool,
        stop: &Stop<'_>,
    ) -> Result<BTreeMap<RepoName, Checks>> {
        stop.heed()?;
        let mut ran = if !asked || due.is_empty() {
            BTreeMap::new()
        } else {
            match self.run(s, state, due, siblings, stop) {
                Ok(ran) => ran,
                Err(_) if stop.asked() => return Err(stop.error()),
                // The next state gets its own chance.
                Err(e) => {
                    let skipped = due.iter().map(|r| (r.clone(), Checks::skipped(&e)));
                    skipped.collect()
                }
            }
        };
        let mut told = BTreeMap::new();
        for (repo, _) in state.iter().filter(|(_, at)| at.tracked) {
            let checks = if repo_cfg(s.core(), repo)?.checks.is_empty() {
                Checks::None
            } else if !asked {
                Checks::NotAsked
            } else {
                ran.remove(repo).unwrap_or(Checks::NotNeeded)
            };
            told.insert(repo.clone(), checks);
        }
        Ok(told)
    }

    /// Put `state` together and run the checks of `due` in it.
    fn run(
        &self,
        s: &Server<'_, '_>,
        state: &WorkState,
        due: &BTreeSet<RepoName>,
        siblings: &BTreeMap<RepoName, Result<Prepared>>,
        stop: &Stop<'_>,
    ) -> Result<BTreeMap<RepoName, Checks>> {
        let core = s.core();
        let mut told = BTreeMap::new();
        let mut here: BTreeSet<&RepoName> = BTreeSet::new();
        let mut supplies: BTreeMap<RepoName, Supply> = BTreeMap::new();
        for repo in due {
            let cfg = repo_cfg(core, repo)?;
            let supply = siblings[repo].clone().and_then(|ready| {
                let git = git_of(core, repo)?;
                let layout = Some(self.layout());
                siblings::place(&core.store, git, cfg, repo, layout, &ready)
            });
            match supply {
                Ok(supply) => {
                    supplies.extend(supply.into_iter().map(|s| (s.repo.clone(), s)));
                    let beside = cfg.check_siblings.iter();
                    here.extend(beside.filter(|r| state.contains_key(*r)));
                    here.insert(repo);
                }
                Err(e) => {
                    told.insert(repo.clone(), Checks::skipped(&without_fix(e)));
                }
            }
        }
        let bench = Bench::open(&core.config.paths.root)?;
        let mut bare = BTreeSet::new();
        for repo in here {
            let place = |ctx: &strata_publish::Ctx| bench.place(ctx, &state[repo]);
            if s.with_publish_ctx(repo, place)?.is_none() {
                bare.insert(repo);
            }
        }
        let supplies: Vec<Supply> = supplies.into_values().collect();
        bench.supply(&supplies)?;
        for repo in due {
            if told.contains_key(repo) {
                continue;
            }
            let cfg = repo_cfg(core, repo)?;
            let needs = once(repo).chain(&cfg.check_siblings);
            let without: Vec<&str> = needs
                .filter(|r| bare.contains(r))
                .map(|r| r.as_str())
                .collect();
            let checks = if without.is_empty() {
                let check =
                    |ctx: &strata_publish::Ctx| bench.check(ctx, CHECK_LIMIT, &|| stop.asked());
                let runs = s.with_publish_ctx(repo, check)?;
                Checks::ran(runs.ok_or_else(|| stop.error())?)
            } else {
                Checks::Skipped {
                    reason: DEPS_NOT_SEALED.into(),
                    message: format!(
                        "no dependency set is sealed for the install inputs of {}",
                        without.join(", ")
                    ),
                    error: None,
                }
            };
            told.insert(repo.clone(), checks);
        }
        bench.close()?;
        Ok(told)
    }
}

/// What a publish says to do about a missing sibling is not for a fork, which
/// takes no other repos.
fn without_fix(mut e: StrataError) -> StrataError {
    if let Some(Value::Object(detail)) = &mut e.detail {
        detail.remove("fix");
    }
    e
}
