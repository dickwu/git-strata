//! Repos: the configured checkout, when main was last fetched, and what is
//! published but not on origin. Only the store and local refs are read:
//! nothing is fetched and no ref is written.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};
use strata_daemon::periodic_fetch::{FETCHING, SKIPPED};
use strata_deps::{ChainState, PublishChain};
use strata_gitio::Git;
use strata_publish::chain_ref;
use strata_types::{Code, CommitOid, RepoConfig, RepoName, StrataError, serde_rfc3339};

use super::probe::{Probe, Sink};
use super::report::{Check, Status, check_id, first_line};
use super::step::{Step, Target};
use super::store::{Base, Shared, open_id, when_unread};
use crate::Result;

const CHECKOUT: &str = "checkout";
const FETCH: &str = "fetch";
const CHAIN: &str = "chain";
/// Commits are counted up to here.
const COUNT_MAX: u32 = 1001;

/// A repo whose checkout opened.
#[derive(Clone)]
pub(super) struct Repo {
    pub cfg: RepoConfig,
    pub git: Git,
    /// Where main is; `None` when the `fetch` check says it is not known.
    pub tip: Option<CommitOid>,
    /// When main was last fetched, for a "behind" that may be old.
    pub fetched: Value,
}

/// Each repo looked at, or the check that says why it could not be opened.
pub(super) type Repos = BTreeMap<RepoName, std::result::Result<Repo, String>>;

impl Repo {
    /// The commits from `a` to `b`, for people: at most [`COUNT_MAX`].
    pub(super) fn commits(&self, a: &CommitOid, b: &CommitOid) -> Result<u32> {
        self.git.count_between(a, b, COUNT_MAX)
    }

    /// Whether `tip` has `commit`; not when nobody can say.
    pub(super) fn has(&self, tip: &CommitOid, commit: &CommitOid) -> bool {
        self.git.is_ancestor(commit, tip).unwrap_or(false)
    }

    /// What is published to its branch, beside what origin has of it.
    fn chain(&self) -> Result<Option<PublishChain>> {
        strata_deps::publish_chain(&self.git, &self.cfg.publish.branch)
    }

    /// Whether origin had `commit` when it was last fetched.
    pub(super) fn pushed(&self, commit: &CommitOid) -> bool {
        let chain = self.chain().ok().flatten();
        chain.is_some_and(|c| self.has(&c.origin, commit))
    }

    /// What brings `commit` to origin, which does not have it. A push that
    /// has to replay the chain first sends copies of its commits, and so none
    /// of them.
    pub(super) fn bring(&self, commit: &CommitOid) -> Step {
        let top = self.git.read_ref(&chain_ref(&self.cfg.publish.branch));
        if let Ok(top) = top
            && !top.is_some_and(|top| self.has(&top, commit))
        {
            return Step::PublishOffChain;
        }
        match self.chain().ok().flatten().map(|c| c.state) {
            // Origin's branch is not known here; a push fetches it first.
            None | Some(ChainState::Leads) => Step::Push,
            Some(ChainState::Rewound) => Step::PublishRewound,
            Some(_) => Step::PublishOffChain,
        }
    }
}

/// What brings the publish chain of the repo `name` to origin.
pub(super) fn push_step(base: &Base, name: &RepoName, repo: &Repo) -> Step {
    let chain = repo.chain().ok().flatten();
    chain.map_or(Step::Push, |c| step_of(base, name, c.state))
}

/// The same for a chain in `state`.
fn step_of(base: &Base, name: &RepoName, state: ChainState) -> Step {
    match state {
        ChainState::Rewound => Step::Rewound,
        // A push replays the chain itself where it asks nobody.
        ChainState::Diverged if base.pins.needs_confirm(Some(&base.config), name) => Step::Chain,
        ChainState::Diverged => Step::PushReplay,
        _ => Step::Push,
    }
}

fn object(name: &RepoName) -> String {
    format!("repo:{name}")
}

/// The id of the check that says where main is.
pub(super) fn fetch_id(name: &RepoName) -> String {
    check_id(&object(name), FETCH)
}

/// The checks of a repo that cannot be looked at because of `by`.
pub(super) fn blocked(name: &RepoName, by: &str) -> Vec<Check> {
    let object = object(name);
    [CHECKOUT, FETCH, CHAIN]
        .map(|check| Check::blocked(&object, check, by))
        .into()
}

/// The checkout and main as last fetched. `shared` is missing when the store
/// cannot be read; `used`: a session has the repo, or nobody can say; `at` is
/// what a longer run looks at.
pub(super) fn probe(
    base: &Arc<Base>,
    shared: Option<&Arc<Shared>>,
    name: &RepoName,
    used: bool,
    at: &Target,
) -> Probe<Option<Repo>> {
    let (base, shared, name) = (base.clone(), shared.cloned(), name.clone());
    Probe {
        object: object(&name),
        owes: &[CHECKOUT, FETCH],
        at: Target {
            repo: Some(name.clone()),
            ..at.clone()
        },
        run: Box::new(move |sink| look(&base, shared.as_deref(), &name, used, sink)),
    }
}

/// The check among `found` that kept the repo `name` from being opened.
pub(super) fn obstacle(name: &RepoName, found: &[Check]) -> String {
    let object = object(name);
    let stop = |c: &&Check| c.object == object && c.status != Status::Pass;
    let stop = found.iter().find(stop).map(Check::id);
    stop.unwrap_or_else(|| check_id(&object, CHECKOUT))
}

/// The publish chain of a repo, blocked when the repo did not open.
pub(super) fn chain_probe(
    base: &Arc<Base>,
    name: &RepoName,
    repo: &std::result::Result<Repo, String>,
    at: &Target,
) -> Probe<()> {
    let (base, name, repo) = (base.clone(), name.clone(), repo.clone());
    Probe {
        object: object(&name),
        owes: &[CHAIN],
        at: Target {
            repo: Some(name.clone()),
            ..at.clone()
        },
        run: Box::new(move |sink| {
            sink.add(match &repo {
                Ok(repo) => chain(&base, &name, repo),
                Err(by) => Check::blocked(&object(&name), CHAIN, by),
            })
        }),
    }
}

fn look(
    base: &Base,
    shared: Option<&Shared>,
    name: &RepoName,
    used: bool,
    sink: &Sink<Option<Repo>>,
) -> Option<Repo> {
    let object = object(name);
    let Ok(cfg) = base.config.repo(name) else {
        let next = Step::EditConfig.next(&Target::default());
        sink.add(Check::fail(&object, CHECKOUT, "not_configured", next));
        let by = check_id(&object, CHECKOUT);
        sink.add(Check::blocked(&object, FETCH, &by));
        return None;
    };
    let at = target(name, cfg);
    let path = json!({ "path": cfg.path });
    let (fetch, fetched) = last_fetch(shared, name, &object, &at);
    let git = match Git::open(&cfg.path) {
        Ok(git) => git,
        Err(e) => {
            sink.add(git_error(&object, CHECKOUT, &e, &at).with(path));
            sink.add(fetch);
            return None;
        }
    };
    sink.add(Check::pass(&object, CHECKOUT).with(path));
    let tip = strata_deps::main_tip(cfg, &git);
    sink.add(match &tip {
        Err(e) => git_error(&object, FETCH, e, &at),
        // Nothing can be compared with main, whatever was recorded. Nothing
        // is before the first session.
        Ok(None) if fetch.status == Status::Pass && used => {
            let next = Step::FirstFetch.next(&at);
            Check::warn(&object, FETCH, "no_tracking_ref", next).with(json!({ "ok_at": fetched }))
        }
        Ok(None) if fetch.status == Status::Pass => fetch.because("never_fetched"),
        Ok(_) => fetch,
    });
    Some(Repo {
        cfg: cfg.clone(),
        git,
        tip: tip.ok().flatten(),
        fetched,
    })
}

fn target(name: &RepoName, cfg: &RepoConfig) -> Target {
    Target {
        repo: Some(name.clone()),
        checkout: Some(cfg.path.clone()),
        ..Target::default()
    }
}

/// A git read that failed: the path is no usable checkout, or git has some
/// other trouble there.
fn git_error(object: &str, name: &'static str, e: &StrataError, at: &Target) -> Check {
    let step = match e.code {
        Code::NoSuchPath | Code::InvalidInput | Code::NoSuchRepo => Step::FixCheckout,
        _ => Step::GitFailed,
    };
    Check::error(object, name, e, step.next(at))
}

/// The last fetch the daemon recorded, and when one last worked.
fn last_fetch(
    shared: Option<&Shared>,
    name: &RepoName,
    object: &str,
    at: &Target,
) -> (Check, Value) {
    let time = |t| serde_rfc3339::format(&t).ok();
    let never = |check| (check, Value::Null);
    let Some(shared) = shared else {
        return never(Check::blocked(object, FETCH, &open_id()));
    };
    let last = match shared.store.repo_fetch(name) {
        Ok(Some(last)) => last,
        Ok(None) => return never(Check::pass(object, FETCH).because("no_fetch_recorded")),
        Err(e) => return never(Check::error(object, FETCH, &e, when_unread(&e))),
    };
    let check = match last.error.as_deref() {
        _ if last.ok => Check::pass(object, FETCH),
        // Under way, cut off by a stop, or given up for other work: the
        // daemon fetches again by itself.
        Some(FETCHING | SKIPPED) => Check::pass(object, FETCH).because("fetch_unfinished"),
        error => Check::warn(object, FETCH, "fetch_failed", Step::TestFetch.next(at))
            .with(json!({ "error": error.map(first_line) })),
    };
    let ok_at = json!(last.ok_at.and_then(time));
    let shown = json!({ "at": time(last.at), "ok_at": ok_at });
    (check.with(shown), ok_at)
}

/// Whether origin has what was published.
fn chain(base: &Base, name: &RepoName, repo: &Repo) -> Check {
    let object = object(name);
    let cfg = &repo.cfg;
    let at = target(name, cfg);
    let branch = &cfg.publish.branch;
    let pass = |reason: &str| Check::pass(&object, CHAIN).because(reason);
    let warn = |reason: &str, step: Step| Check::warn(&object, CHAIN, reason, step.next(&at));
    let fail = |reason: &str, step: Step| Check::fail(&object, CHAIN, reason, step.next(&at));
    let error = |e: StrataError| git_error(&object, CHAIN, &e, &at);
    let check = match repo.chain() {
        // Origin's branch is not known; that matters once something waits.
        Ok(None) => match repo.git.read_ref(&chain_ref(branch)) {
            Ok(None) => pass("nothing_published"),
            Ok(Some(_)) => warn("no_tracking_ref", Step::FirstFetch),
            Err(e) => error(e),
        },
        Ok(Some(c)) => match (c.state, &c.top) {
            (ChainState::Absent, _) => pass("nothing_published"),
            (ChainState::Leads, Some(top)) => warn("unpushed", Step::Push)
                .with(json!({ "commits": repo.commits(&c.origin, top).ok() })),
            (ChainState::Diverged, _) => fail("chain_diverged", step_of(base, name, c.state)),
            (ChainState::Rewound, _) => fail("chain_rewound", step_of(base, name, c.state)),
            _ => pass("ok"),
        },
        Err(e) => error(e),
    };
    check.with(json!({ "branch": branch }))
}
