//! The config, the store, and what the store lists as open: publishes,
//! dependency proposals and directories of removed sessions. All through the
//! read-only store handle.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use strata_deps::{Proposal, ProposalState};
use strata_gitio::Git;
use strata_publish::Place;
use strata_store::{
    DepsAuto, DepsAutoState, PublishPhase, PublishRecord, RefChange, RefOp, RefOutcome,
    SessionRecord, Store,
};
use strata_types::{
    Code, CommitOid, Config, RepoName, STORE_SCHEMA, SessionId, StrataError, SyncDeps,
    WorkspaceState, serde_rfc3339,
};

use super::daemon::{Daemon, Work};
use super::files;
use super::probe::{Probe, Sink};
use super::repo::{Repo, Repos, push_step};
use super::report::{Check, LIST_MAX, Status, check_id, first_line};
use super::step::{Next, Step, Target};
use crate::Result;
use crate::ctx::Ctx;
use crate::ro;
use crate::tty::Pins;

pub(super) const CONFIG: &str = "config";
pub(super) const READABLE: &str = "readable";
pub(super) const OBJECT: &str = "store";
pub(super) const OPEN: &str = "open";
const SESSIONS: &str = "sessions";
const PUBLISHES: &str = "publishes";
const PROPOSALS: &str = "proposals";
/// These two only when the run covers every session and repo.
const INTEGRITY: &str = "integrity";
const LEFTOVERS: &str = "leftovers";
const FINISHED: &str = "finished";
const DECIDED: &str = "decided";
/// The daemon looks for something to install once in `CATCH_UP_EVERY`. What
/// three looks left alone does not get to its install.
const INSTALL_STARTS: Duration = Duration::from_secs(3 * strata_daemon::CATCH_UP_EVERY.as_secs());
/// The work that installs a proposal's dependencies: the daemon's own, or a
/// human's `deps approve`.
const INSTALLS: [&str; 3] = ["deps_install", "deps_approve", "deps_rollout"];
/// The same, and the work that has the repo to itself for minutes: the
/// daemon's install waits for it.
const HOLD_REPO: [&str; 6] = [
    "deps_install",
    "deps_approve",
    "deps_rollout",
    "publish",
    "publish_execute",
    "push",
];

/// What every probe behind the config builds on.
pub(super) struct Base {
    pub config: Config,
    pub pins: Pins,
    pub daemon: Arc<Daemon>,
}

/// The same with the store, once it opened.
pub(super) struct Shared {
    pub base: Arc<Base>,
    pub store: Store,
    /// Whether the store has this CLI's schema; the daemon still has to
    /// migrate an older one.
    current: bool,
}

/// What this run covers.
#[derive(Clone, Debug, Default)]
pub(super) struct Scope {
    /// The session's id, or the selector as given while the store cannot say
    /// whose it is; `None` = every session.
    pub session: Option<String>,
    /// `None` = every repo.
    pub repos: Option<BTreeSet<RepoName>>,
}

impl Scope {
    /// The same once `sessions` were read. A session named without a repo
    /// covers its own repos: none while nobody can say which it has.
    pub(super) fn of(self, sessions: &[SessionRecord]) -> Scope {
        if self.session.is_none() {
            return self;
        }
        let id = sessions.first().map(|r| r.manifest.id.to_string());
        Scope {
            session: id.or(self.session),
            repos: self.repos.or_else(|| Some(repos_of(sessions))),
        }
    }

    pub(super) fn repo(&self, repo: &RepoName) -> bool {
        self.repos.as_ref().is_none_or(|r| r.contains(repo))
    }

    /// The repos it names, else all of `config`.
    pub(super) fn repos_or_all(&self, config: &Config) -> BTreeSet<RepoName> {
        match &self.repos {
            Some(repos) => repos.clone(),
            None => config.repos.keys().cloned().collect(),
        }
    }

    fn publish(&self, p: &PublishRecord) -> bool {
        let session = |id: &SessionId| self.session.as_ref().is_none_or(|s| s == id.as_str());
        p.group
            .batches
            .iter()
            .any(|b| self.repo(&b.repo) && session(&b.session))
    }

    /// Whether an operation the daemon timed is this scope's. It has to name
    /// what was asked for; one of a session over several repos names none.
    pub(super) fn operation(&self, op: &Value) -> bool {
        let repo = |name: &str| {
            let named = |r: &BTreeSet<RepoName>| r.iter().any(|r| r.as_str() == name);
            self.repos.as_ref().is_none_or(named)
        };
        match &self.session {
            Some(s) => op["session"] == **s && op["repo"].as_str().is_none_or(repo),
            None => self.repos.is_none() || op["repo"].as_str().is_some_and(repo),
        }
    }
}

pub(super) fn repos_of(sessions: &[SessionRecord]) -> BTreeSet<RepoName> {
    let repos = sessions.iter().flat_map(|r| r.manifest.repos.keys());
    repos.cloned().collect()
}

pub(super) fn config(ctx: &Ctx) -> (Check, Option<Config>) {
    let path = json!({ "path": ctx.paths.config_file });
    let (check, config) = match ctx.config() {
        Ok(config) => {
            let shown = json!({ "root": config.paths.root, "repos": config.repos.len() });
            (Check::pass(CONFIG, READABLE).with(shown), Some(config))
        }
        Err(e) => {
            let next = Step::EditConfig.next(&Target::default());
            let c = Check::error(CONFIG, READABLE, &e, next);
            (c.with(whereabouts(&e)), None)
        }
    };
    (check.with(path), config)
}

/// Which rule of the config is broken and where. Of a syntax error only the
/// position: the parser goes on to quote the line.
fn whereabouts(e: &StrataError) -> Value {
    let Some(detail) = &e.detail else {
        return Value::Null;
    };
    let mut at = json!({});
    for name in ["rule", "repo", "field"] {
        if !detail[name].is_null() {
            at[name] = detail[name].clone();
        }
    }
    let position = detail["message"].as_str().map(first_line);
    if let Some(position) = position.filter(|l| l.starts_with("TOML parse error at ")) {
        at["position"] = json!(position);
    }
    at
}

/// The store's checks when it cannot be opened at all.
pub(super) fn blocked(by: &str, whole: bool) -> Vec<Check> {
    let lists = [SESSIONS, PUBLISHES, PROPOSALS].into_iter();
    lists
        .chain([INTEGRITY, LEFTOVERS].into_iter().filter(|_| whole))
        .map(|name| Check::blocked(OBJECT, name, by))
        .collect()
}

/// The id of the check everything in the store depends on.
pub(super) fn open_id() -> String {
    check_id(OBJECT, OPEN)
}

/// What to do about a read of the store that failed.
pub(super) fn when_unread(e: &StrataError) -> Next {
    let step = match e.code {
        Code::Unsupported => Step::UpdateCli,
        // Another process is at it just now.
        Code::Busy => Step::DaemonStatus,
        _ => Step::KeepStore,
    };
    step.next(&Target::default())
}

/// `at` is what a longer run looks at.
pub(super) fn open(base: &Arc<Base>, at: &Target) -> Probe<Option<Arc<Shared>>> {
    let base = base.clone();
    Probe {
        object: OBJECT.into(),
        owes: &[OPEN],
        at: at.clone(),
        run: Box::new(move |sink| {
            let (check, store) = opened(&base);
            let current = check.status == Status::Pass;
            sink.add(check);
            store.map(|store| {
                Arc::new(Shared {
                    base,
                    store,
                    current,
                })
            })
        }),
    }
}

fn opened(base: &Base) -> (Check, Option<Store>) {
    let read = ro::open_store(&base.config).and_then(|s| Ok((s.schema_version()?, s)));
    match read {
        Ok((schema, store)) => {
            let check = if schema < STORE_SCHEMA {
                // The daemon migrates the store as it starts.
                Check::warn(OBJECT, OPEN, "store_not_migrated", base.daemon.recover())
            } else {
                Check::pass(OBJECT, OPEN)
            };
            let shown = json!({ "schema": schema, "cli_schema": STORE_SCHEMA });
            (check.with(shown), Some(store))
        }
        Err(e) if e.code == Code::NoSuchPath => (no_database(base), None),
        Err(e) => (Check::error(OBJECT, OPEN, &e, when_unread(&e)), None),
    }
}

/// The daemon creates the store as it starts, but not beside the data of one
/// that was lost, and not while its volume is away.
fn no_database(base: &Base) -> Check {
    let root = &base.config.paths.root;
    let lost = || Step::StoreLost.next(&Target::default());
    let mut data = false;
    for dir in ["bases", "deps", "sessions"] {
        match files::filled(&root.join(dir)) {
            Ok(filled) => data |= filled,
            Err(e) => return Check::error(OBJECT, OPEN, &e, lost()),
        }
    }
    let (reason, next) = if data {
        ("store_db_missing", lost())
    } else if unmounted(root) {
        ("store_missing", Step::MountStore.next(&Target::default()))
    } else {
        ("store_missing", base.daemon.recover())
    };
    Check::fail(OBJECT, OPEN, reason, next).with(json!({ "root": root }))
}

/// Whether `path` is on a volume that is not there.
fn unmounted(path: &Path) -> bool {
    let mounts = Some(Path::new("/Volumes"));
    let volume = path.ancestors().find(|p| p.parent() == mounts);
    volume.is_some_and(|v| files::present(v).is_ok_and(|there| !there))
}

/// What the store lists, whole. A list that was not read is `None`, and a
/// check says why.
#[derive(Default)]
pub(super) struct Lists {
    pub sessions: Option<Vec<SessionRecord>>,
    pub publishes: Option<Vec<PublishRecord>>,
    pub proposals: Option<Vec<(Proposal, Option<DepsAuto>)>>,
    /// The session `--session` names, or why there is none.
    pub named: Option<Result<SessionRecord>>,
}

impl Lists {
    pub(super) fn or(self, more: Lists) -> Lists {
        Lists {
            sessions: self.sessions.or(more.sessions),
            publishes: self.publishes.or(more.publishes),
            proposals: self.proposals.or(more.proposals),
            named: self.named.or(more.named),
        }
    }
}

/// Reads one list into its place; the count is its length.
type Read = fn(&Store, &mut Lists) -> Result<usize>;

/// One probe for each list, so that a slow one keeps no other back.
pub(super) fn lists(shared: &Arc<Shared>, at: &Target) -> Vec<Probe<Lists>> {
    fn keep<T>(place: &mut Option<Vec<T>>, rows: Vec<T>) -> Result<usize> {
        Ok(place.insert(rows).len())
    }
    let lists: [(&'static [&'static str; 1], Read); 3] = [
        (&[SESSIONS], |store, l| {
            keep(&mut l.sessions, ro::live(store)?)
        }),
        (&[PUBLISHES], |store, l| {
            keep(&mut l.publishes, store.open_publishes()?)
        }),
        (&[PROPOSALS], |store, l| {
            keep(&mut l.proposals, with_installs(store)?)
        }),
    ];
    let probe = |(owes, read): (&'static [&'static str; 1], Read)| {
        let shared = shared.clone();
        let run = move |sink: &Sink<Lists>| {
            let mut lists = Lists::default();
            sink.add(match read(&shared.store, &mut lists) {
                Ok(count) => Check::pass(OBJECT, owes[0]).with(json!({ "count": count })),
                Err(e) => Check::error(OBJECT, owes[0], &e, when_unread(&e)),
            });
            lists
        };
        Probe {
            object: OBJECT.into(),
            owes,
            at: at.clone(),
            run: Box::new(run),
        }
    };
    lists.into_iter().map(probe).collect()
}

fn with_installs(store: &Store) -> Result<Vec<(Proposal, Option<DepsAuto>)>> {
    strata_deps::open_proposals(store, None)?
        .into_iter()
        .map(|p| {
            let auto = store.deps_auto(p.id)?;
            Ok((p, auto))
        })
        .collect()
}

/// The reads that go over the whole store.
pub(super) fn whole(shared: &Arc<Shared>) -> [Probe<()>; 2] {
    let probe = |owes: &'static [&'static str], look: fn(&Shared) -> Check| -> Probe<()> {
        let shared = shared.clone();
        Probe {
            object: OBJECT.into(),
            owes,
            at: Target::default(),
            run: Box::new(move |sink| sink.add(look(&shared))),
        }
    };
    [
        probe(&[INTEGRITY], integrity),
        probe(&[LEFTOVERS], leftovers),
    ]
}

/// The store's own check. It holds one snapshot throughout, and a migration
/// gives up when a reader stays: so not before the store has this schema, nor
/// beside a daemon that may be starting.
fn integrity(shared: &Shared) -> Check {
    let daemon = &shared.base.daemon;
    if !daemon.known() {
        return Check::blocked(OBJECT, INTEGRITY, &daemon.blocker());
    }
    if !shared.current {
        return Check::blocked(OBJECT, INTEGRITY, &open_id());
    }
    match shared.store.quick_check() {
        Ok(()) => Check::pass(OBJECT, INTEGRITY),
        Err(e) => Check::error(OBJECT, INTEGRITY, &e, when_unread(&e)),
    }
}

/// Directories of sessions that are gone.
fn leftovers(shared: &Shared) -> Check {
    let root = &shared.base.config.paths.root;
    // The search takes a directory it cannot read for an empty one.
    for dir in ["sessions", "sessions/.repos"] {
        if let Err(e) = files::filled(&root.join(dir)) {
            return Check::error(OBJECT, LEFTOVERS, &e, when_unread(&e));
        }
    }
    match strata_session::removed_leftovers(&shared.store, root) {
        Ok(found) if found.is_empty() => Check::pass(OBJECT, LEFTOVERS),
        Ok(found) => {
            let paths: Vec<_> = found.iter().take(LIST_MAX).map(leftover_path).collect();
            let next = Step::Gc.next(&Target::default());
            Check::warn(OBJECT, LEFTOVERS, "removed_session_dirs", next)
                .with(json!({ "count": found.len(), "paths": paths }))
        }
        Err(e) => Check::error(OBJECT, LEFTOVERS, &e, when_unread(&e)),
    }
}

fn leftover_path(l: &strata_session::Leftover) -> &Path {
    match l {
        strata_session::Leftover::BaseStaging { path, .. }
        | strata_session::Leftover::RemovedSession { path, .. } => path,
    }
}

/// One probe for each publish of `scope` that has not ended.
pub(super) fn publishes(
    shared: &Arc<Shared>,
    lists: &Lists,
    scope: &Scope,
    repos: &Repos,
    at: &Target,
) -> Vec<Probe<()>> {
    let open = lists.publishes.iter().flatten();
    open.filter(|p| scope.publish(p))
        .map(|p| -> Probe<()> {
            let (shared, p) = (shared.clone(), p.clone());
            let repo = p.group.batches.first().and_then(|b| repos.get(&b.repo));
            let repo = repo.cloned();
            Probe {
                object: format!("publish:{}", p.group.id),
                owes: &[FINISHED],
                at: at.clone(),
                run: Box::new(move |sink| sink.add(publish(&shared, &p, repo.as_ref()))),
            }
        })
        .collect()
}

/// `repo` as this run looked at it, or the check that kept it from being opened.
type Looked<'a> = Option<&'a std::result::Result<Repo, String>>;

fn publish(shared: &Shared, p: &PublishRecord, repo: Looked<'_>) -> Check {
    let object = format!("publish:{}", p.group.id);
    let sessions: BTreeSet<&SessionId> = p.group.batches.iter().map(|b| &b.session).collect();
    let repos: BTreeSet<&RepoName> = p.group.batches.iter().map(|b| &b.repo).collect();
    let check = match p.phase {
        PublishPhase::Unknown => left(shared, &object, p, repo),
        PublishPhase::Done => Check::pass(&object, FINISHED),
        PublishPhase::Running => {
            // Of a publish to several repos the request may name another one,
            // and while it moves the sessions there is only the request.
            let work = Work {
                kinds: &["publish", "publish_execute"],
                session: None,
                repos: &[],
            };
            let still = || {
                let now = shared.store.publish_record(p.group.id)?;
                Ok(now.is_some_and(|now| now.phase == PublishPhase::Running))
            };
            let daemon = &shared.base.daemon;
            let interrupted = || left(shared, &object, p, repo);
            daemon
                .settle((&object, FINISHED), &work, still, "running", interrupted)
                .unwrap_or_else(|e| Check::error(&object, FINISHED, &e, when_unread(&e)))
        }
    };
    check.with(json!({
        "repos": repos, "sessions": sessions, "started": serde_rfc3339::format(&p.started).ok(),
    }))
}

/// A publish that nobody works on any more. An unknown one keeps its repo from
/// taking any other until it is settled (`strata_publish::reconcile_unknown_at`),
/// and any publish to the repo fetches and settles first: only what that leaves
/// open is a finding. One still running holds up only its own sessions: their
/// publishes, moves and removal. The daemon's next start makes it unknown, so a
/// push that it needs comes before that.
fn left(shared: &Shared, object: &str, p: &PublishRecord, repo: Looked<'_>) -> Check {
    let base = &shared.base;
    let daemon = &base.daemon;
    let commit = match commit_of(&shared.store, p) {
        Ok(commit) => commit,
        Err(e) => return Check::error(object, FINISHED, &e, when_unread(&e)),
    };
    let running = p.phase == PublishPhase::Running;
    let reason = if running {
        "publish_interrupted"
    } else {
        "publish_unknown"
    };
    let name = p.group.batches.first().map(|b| &b.repo);
    let at = Target {
        repo: name.cloned(),
        ..Target::default()
    };
    let shown = json!({ "commit": commit });
    let fail = |next: Next| Check::fail(object, FINISHED, reason, next).with(shown.clone());
    let pass = |reason: &str| {
        let ends = Check::pass(object, FINISHED).because(reason);
        ends.with(shown.clone())
    };
    let configured = name.filter(|name| base.config.repos.contains_key(name));
    let (name, repo) = match (configured, repo) {
        (Some(name), Some(Ok(repo))) => (name, repo),
        (Some(_), Some(Err(by))) => return Check::blocked(object, FINISHED, by),
        // Every command refuses a repo that left the config.
        _ => return fail(Step::RepoGone.next(&at)),
    };
    let place = match strata_publish::place_of(&shared.store, &repo.git, name, p) {
        Ok(place) => place,
        Err(e) => {
            let next = match e.code {
                // Only the store answers these.
                Code::Busy | Code::Corrupt => when_unread(&e),
                _ => Step::GitFailed.next(&at),
            };
            return Check::error(object, FINISHED, &e, next);
        }
    };
    match place {
        // It has to start in any case.
        _ if running && !daemon.up() => fail(daemon.recover()),
        // What settles the chain settles this as well.
        Place::Chain { branch, commit } if branch == repo.cfg.publish.branch => {
            fail(push_step(base, name, repo).next(&at)).with(json!({ "commit": commit }))
        }
        Place::Chain { branch, commit } => fail(Step::PublishOffChain.next(&at))
            .with(json!({ "branch": branch, "commit": commit })),
        _ if running => fail(daemon.recover()),
        Place::Origin => pass("landed"),
        // The next publish has to read that branch, and origin may have lost it.
        Place::Nowhere { branch: Some(b) } if b != repo.cfg.publish.branch => {
            let next = Step::PublishBranch.next(&at);
            let evidence = json!({ "commit": commit, "branch": b });
            Check::warn(object, FINISHED, reason, next).with(evidence)
        }
        Place::Nowhere { .. } => pass("not_landed"),
        Place::Staging(dir) => fail(Step::PublishStaging.next(&at)).with(json!({ "staging": dir })),
        Place::Untold => fail(Step::PublishShallow.next(&at)),
    }
}

/// The commit a publish wrote, as its reconciliation reads it
/// (`strata_publish::reconcile_unknown_at`): the one in its outcome, else the
/// last update of the chain recorded for it, as a publish that a daemon start
/// closed has no outcome.
fn commit_of(store: &Store, p: &PublishRecord) -> Result<Option<CommitOid>> {
    let outcome = p.outcome.as_ref().and_then(|o| o["commit"].as_str());
    if let Some(commit) = outcome {
        return Ok(CommitOid::try_from(commit.to_owned()).ok());
    }
    let written = |c: &RefChange| c.op == RefOp::UpdateRef && c.outcome == RefOutcome::Applied;
    let changes = store.ref_changes(p.group.id)?;
    Ok(changes.into_iter().rfind(written).map(|c| c.new))
}

/// One probe for each dependency proposal of `scope` that is still open.
pub(super) fn open_proposals(
    shared: &Arc<Shared>,
    lists: &Lists,
    scope: &Scope,
    at: &Target,
) -> Vec<Probe<()>> {
    let open = lists.proposals.iter().flatten();
    open.filter(|(p, _)| scope.repo(&p.repo))
        .map(|(p, auto)| -> Probe<()> {
            let (shared, p, auto) = (shared.clone(), p.clone(), auto.clone());
            Probe {
                object: format!("proposal:{}", p.id),
                owes: &[DECIDED],
                at: at.clone(),
                run: Box::new(move |sink| sink.add(proposal(&shared, &p, auto.as_ref()))),
            }
        })
        .collect()
}

fn proposal(shared: &Shared, p: &Proposal, auto: Option<&DepsAuto>) -> Check {
    let object = format!("proposal:{}", p.id);
    let check = match &p.state {
        ProposalState::AwaitingPublish => Check::pass(&object, DECIDED).because("awaiting_publish"),
        ProposalState::Pending => pending(shared, &object, p, auto),
        ProposalState::Applied | ProposalState::Superseded { .. } => Check::pass(&object, DECIDED),
    };
    let origin = match &p.origin {
        strata_deps::ProposalOrigin::Main => Value::Null,
        strata_deps::ProposalOrigin::Session { session } => json!(session),
    };
    check.with(json!({
        "repo": p.repo, "session": origin, "created": serde_rfc3339::format(&p.created).ok(),
    }))
}

/// A proposal nobody has applied: with `deps = "apply"` the daemon installs
/// it and moves the sessions by itself, else a human approves it.
fn pending(shared: &Shared, object: &str, p: &Proposal, auto: Option<&DepsAuto>) -> Check {
    let base = &shared.base;
    let pass = |reason: &str| Check::pass(object, DECIDED).because(reason);
    let Some(cfg) = base.config.repos.get(&p.repo) else {
        // Nothing waits for it.
        return pass("not_configured");
    };
    let forked = match parents_it_moves(&shared.store, &cfg.path, p) {
        Ok(forked) => forked,
        Err(e) => return Check::error(object, DECIDED, &e, when_unread(&e)),
    };
    let at = Target {
        proposal: Some(p.id),
        forked,
        ..Target::default()
    };
    let warn = |reason: &str, step: Step| Check::warn(object, DECIDED, reason, step.next(&at));
    let repos = [&p.repo];
    let work = |kinds| Work {
        kinds,
        session: None,
        repos: &repos,
    };
    if base.daemon.lists(&work(&INSTALLS)) == Some(true) {
        return pass("installing");
    }
    let sealed = match strata_deps::find_set(&shared.store, &p.repo, &p.to) {
        Ok(set) => set.is_some(),
        Err(e) => return Check::error(object, DECIDED, &e, when_unread(&e)),
    };
    let policy = base.pins.sync_deps(&base.config, &p.repo);
    match (policy, auto.map(|a| a.state)) {
        // The daemon takes what is installed, whoever did it, also after its
        // own install failed.
        (SyncDeps::Apply, _) if sealed => pass("ready"),
        (_, Some(DepsAutoState::InstallFailed)) if !sealed => {
            let error = auto.and_then(|a| a.error.as_ref());
            let staging = error.map(|e| &e["detail"]["staging"]);
            let next = Step::RetryInstall.next(&at);
            Check::fail(object, DECIDED, "install_failed", next).with(json!({ "staging": staging }))
        }
        (SyncDeps::Confirm, _) => warn("awaiting_approval", Step::Approve),
        (SyncDeps::Apply, Some(DepsAutoState::Ready | DepsAutoState::Applied)) => pass("ready"),
        (SyncDeps::Apply, _) if !base.daemon.up() => {
            Check::blocked(object, DECIDED, &base.daemon.blocker())
        }
        (SyncDeps::Apply, _) if !base.daemon.had(INSTALL_STARTS, p.created) => {
            pass("awaiting_install")
        }
        // An install that is refused before it begins is not recorded: the
        // daemon only tries again.
        (SyncDeps::Apply, _) => {
            let still = || uninstalled(&shared.store, p);
            let stalled = || warn("install_stalled", Step::TryInstall);
            let check = (object, DECIDED);
            base.daemon
                .settle(check, &work(&HOLD_REPO), still, "awaiting_install", stalled)
                .unwrap_or_else(|e| Check::error(object, DECIDED, &e, when_unread(&e)))
        }
    }
}

/// The sessions that an approval of `p` takes to another commit although a fork
/// can still be merged into them. It passes over a workspace that is not
/// tracked, has these dependencies, or stands on a commit that the proposal's
/// main is without. One on that very main gets the dependencies and stays there.
fn parents_it_moves(store: &Store, checkout: &Path, p: &Proposal) -> Result<Vec<SessionId>> {
    let bases = store.fixed_bases()?;
    // Why git does not tell is for the check of the checkout.
    let moves = |ws: &WorkspaceState| match (&p.head, Git::open(checkout)) {
        (Some(main), _) if *main == ws.head => false,
        (Some(main), Ok(git)) => !matches!(git.is_ancestor(&ws.head, main), Ok(false)),
        _ => true,
    };
    let parents = ro::live(store)?.into_iter().filter(|r| {
        let id = &r.manifest.id;
        let ws = r.manifest.repos.get(&p.repo);
        bases.is_fixed(id)
            && !bases.is_fork(id)
            && ws.is_some_and(|ws| ws.tracked && ws.base.deps != p.to && moves(ws))
    });
    Ok(parents.map(|r| r.manifest.id).collect())
}

/// Whether `p` still waits for an install that did not fail.
fn uninstalled(store: &Store, p: &Proposal) -> Result<bool> {
    let waits = strata_deps::get_proposal(store, p.id)?.state == ProposalState::Pending
        && strata_deps::find_set(store, &p.repo, &p.to)?.is_none();
    let auto = store.deps_auto(p.id)?;
    Ok(waits && auto.is_none_or(|a| a.state == DepsAutoState::Installing))
}
