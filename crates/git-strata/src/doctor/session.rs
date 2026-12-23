//! Sessions: whether each is whole, being worked on, or was left half made
//! or half removed, and what a failed `add` left in it.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use strata_daemon::fetch_after::shadow_dir;
use strata_session::ADD_STAGING_PREFIX;
use strata_store::{Lifecycle, SessionRecord, Store};
use strata_types::{Code, Config, RepoName, StrataError};

use super::daemon::Work;
use super::files::{names, present};
use super::probe::{Probe, Sink};
use super::report::{Check, LIST_MAX, Status};
use super::step::{Next, Step, Target};
use super::store::{Lists, Shared, when_unread};
use super::workspace;
use crate::Result;
use crate::ro;

const STATE: &str = "state";
const LEFTOVERS: &str = "leftovers";

fn object(session: &str) -> String {
    format!("session:{session}")
}

/// The check of a session that cannot be looked at because of `by`.
pub(super) fn blocked(session: &str, by: &str) -> Check {
    Check::blocked(&object(session), STATE, by)
}

/// The session `selector` names, which must have the repo of `at`, and its
/// state.
pub(super) fn named(shared: &Arc<Shared>, selector: &str, at: &Target) -> Probe<Lists> {
    let (shared, selector, repo) = (shared.clone(), selector.to_owned(), at.repo.clone());
    Probe {
        object: object(&selector),
        owes: &[STATE],
        at: at.clone(),
        run: Box::new(move |sink| {
            let found = find(&shared.store, &selector, repo.as_ref());
            match &found {
                Ok(rec) => look(&shared, rec, repo.as_ref(), sink),
                Err(e) if is_wrong_selector(e) => {}
                Err(e) => {
                    let object = object(&selector);
                    sink.add(Check::error(&object, STATE, e, when_unread(e)));
                    return Lists::default();
                }
            }
            Lists {
                named: Some(found),
                ..Lists::default()
            }
        }),
    }
}

/// The caller asked for something that is not there; the run ends with it.
fn is_wrong_selector(e: &StrataError) -> bool {
    matches!(
        e.code,
        Code::NoSuchSession | Code::AmbiguousMatch | Code::NoSuchRepo
    )
}

fn find(store: &Store, selector: &str, repo: Option<&RepoName>) -> Result<SessionRecord> {
    let id = ro::select(store, selector)?;
    let rec = ro::record(store, &id)?;
    match repo.filter(|r| !rec.manifest.repos.contains_key(r)) {
        Some(r) => Err(StrataError::not_in_session(id.as_str(), r.as_str())),
        None => Ok(rec),
    }
}

/// The state of the session `rec`; only the repo of `at` matters if it has
/// one.
pub(super) fn probe(shared: &Arc<Shared>, rec: &SessionRecord, at: &Target) -> Probe<()> {
    of(shared, rec, at, &[STATE], look)
}

/// What a failed `add` left in the active session `rec`.
pub(super) fn leftovers(shared: &Arc<Shared>, rec: &SessionRecord, at: &Target) -> Probe<()> {
    of(shared, rec, at, &[LEFTOVERS], |shared, rec, repo, sink| {
        sink.add(unadded(shared, rec, repo))
    })
}

fn of(
    shared: &Arc<Shared>,
    rec: &SessionRecord,
    at: &Target,
    owes: &'static [&'static str],
    look: fn(&Shared, &SessionRecord, Option<&RepoName>, &Sink<()>),
) -> Probe<()> {
    let (shared, rec, repo) = (shared.clone(), rec.clone(), at.repo.clone());
    let id = &rec.manifest.id;
    Probe {
        object: object(id.as_str()),
        owes,
        at: Target {
            session: Some(id.clone()),
            ..at.clone()
        },
        run: Box::new(move |sink| look(&shared, &rec, repo.as_ref(), sink)),
    }
}

/// The session's state. It has no workspaces to look at while it is created
/// or removed, which is no finding; else their checks say what is in the way.
fn look<T>(shared: &Shared, rec: &SessionRecord, repo: Option<&RepoName>, sink: &Sink<T>) {
    let state = state(shared, rec);
    let (passed, by) = (state.status == Status::Pass, state.id());
    sink.add(state);
    if passed {
        return;
    }
    let repos = rec.manifest.repos.keys();
    for name in repos.filter(|r| repo.is_none_or(|only| only == *r)) {
        for check in workspace::blocked(&rec.manifest.id, name, &by) {
            sink.add(check);
        }
    }
}

fn state(shared: &Shared, rec: &SessionRecord) -> Check {
    let id = &rec.manifest.id;
    let object = object(id.as_str());
    let daemon = &shared.base.daemon;
    let fail = |reason: &str, next: Next| Check::fail(&object, STATE, reason, next);
    let halfway = |kinds: &[&str], running: &str, interrupted: &str| {
        let work = Work {
            kinds,
            session: Some(id),
            repos: &[],
        };
        let still = || {
            let now = shared.store.session(id)?;
            Ok(now.is_some_and(|now| now.lifecycle == rec.lifecycle))
        };
        // The daemon's next start marks the session, and then a discard
        // takes it.
        let left = || fail(interrupted, daemon.recover());
        daemon
            .settle((&object, STATE), &work, still, running, left)
            .unwrap_or_else(|e| Check::error(&object, STATE, &e, when_unread(&e)))
    };
    let check = match rec.lifecycle {
        Lifecycle::Active | Lifecycle::Removed => Check::pass(&object, STATE),
        Lifecycle::Creating => halfway(
            &["session_create", "new", "fork"],
            "creating",
            "create_interrupted",
        ),
        // `rm`, the close after a publish or a push, or a creation that
        // failed and takes its session back.
        Lifecycle::Removing => halfway(
            &[
                "rm",
                "publish",
                "publish_execute",
                "push",
                "session_create",
                "new",
                "fork",
            ],
            "removing",
            "rm_interrupted",
        ),
        Lifecycle::Unknown => {
            let op = rec.scene.as_ref().map(|s| &s["op"]);
            let (reason, step) = match op.and_then(Value::as_str) {
                Some("new" | "fork") => ("create_interrupted", Step::UndoCreate),
                Some("remove") => ("rm_interrupted", Step::FinishRemove),
                _ => ("state_unknown", Step::Discard),
            };
            let at = Target {
                session: Some(id.clone()),
                ..Target::default()
            };
            fail(reason, step.next(&at))
        }
    };
    check.with(json!({ "ticket": rec.manifest.ticket, "phase": rec.phase }))
}

/// What a failed `add` left, unless one runs. It goes with the session.
fn unadded(shared: &Shared, rec: &SessionRecord, repo: Option<&RepoName>) -> Check {
    let id = &rec.manifest.id;
    let object = object(id.as_str());
    let config = &shared.base.config;
    let at = Target {
        session: Some(id.clone()),
        ..Target::default()
    };
    let error = |e: StrataError| Check::error(&object, LEFTOVERS, &e, Step::Status.next(&at));
    let left = match left_by_add(config, rec, repo) {
        Ok(left) if left.is_empty() => return Check::pass(&object, LEFTOVERS),
        Ok(left) => left,
        Err(e) => return error(e),
    };
    let repos: Vec<&RepoName> = left.iter().map(|(repo, _)| repo).collect();
    let work = Work {
        kinds: &["session_create", "add"],
        session: Some(id),
        repos: &repos,
    };
    let still = || match shared.store.session(id)? {
        Some(now) if now.lifecycle == Lifecycle::Active => {
            Ok(!left_by_add(config, &now, repo)?.is_empty())
        }
        _ => Ok(false),
    };
    let stays = || {
        let paths: Vec<_> = left.iter().take(LIST_MAX).map(|(_, path)| path).collect();
        let next = Step::AddLeftover.next(&at);
        Check::warn(&object, LEFTOVERS, "add_leftover", next)
            .with(json!({ "count": left.len(), "paths": paths }))
    };
    let daemon = &shared.base.daemon;
    daemon
        .settle((&object, LEFTOVERS), &work, still, "adding", stays)
        .unwrap_or_else(error)
}

/// `add` builds a workspace beside the others, moves it into its place and
/// only then records it. Whatever it left is still in one of these, or in the
/// repo's shadow repository.
fn left_by_add(
    config: &Config,
    rec: &SessionRecord,
    only: Option<&RepoName>,
) -> Result<Vec<(RepoName, PathBuf)>> {
    let session = &rec.manifest;
    let wanted = |repo: &RepoName| only.is_none_or(|only| only == repo);
    let mut left = Vec::new();
    for name in names(&session.root)? {
        let built = name
            .to_str()
            .and_then(|n| n.strip_prefix(ADD_STAGING_PREFIX));
        // `<repo>-<hex>`
        let repo = built.and_then(|b| b.rsplit_once('-'));
        let repo = repo.and_then(|(repo, _)| RepoName::try_from(repo.to_owned()).ok());
        left.extend(repo.filter(wanted).map(|r| (r, session.root.join(name))));
    }
    for repo in config.repos.keys() {
        if session.repos.contains_key(repo) || !wanted(repo) {
            continue;
        }
        let shadow = shadow_dir(&config.paths.root, &session.id, repo);
        for path in [session.root.join(repo.as_str()), shadow] {
            if present(&path)? {
                left.push((repo.clone(), path));
            }
        }
    }
    Ok(left)
}
