//! Which sessions are in use. The catch-up pass moves only those after a newer
//! main ([`crate::handlers::catch_up_pass`]): a move takes minutes of the disk
//! that everybody shares, and the checkout may never be looked at again. The
//! moves of all the others wait until somebody uses their session.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_store::{FixedBases, RebasePending, SESSION_IDLE, Store};
use strata_types::{CheckpointReason, Config, MarkByKind, MarkState, RepoName, SessionId};

use crate::handlers::{Server, session_of};
use crate::rpc::Params;
use crate::{IN_USE_FOR, Result};

/// When each session was last used, by [`Use`]. Nothing of it is stored: after a
/// restart of the daemon a session is idle until its next request.
#[derive(Default)]
pub struct Usage {
    last: Mutex<BTreeMap<SessionId, Last>>,
    #[cfg(feature = "test-seams")]
    later: Mutex<std::time::Duration>,
}

#[derive(Clone, Copy, Default)]
struct Last {
    /// When the last work came in, and when some was last done: a publish can
    /// take longer than [`IN_USE_FOR`].
    came: Option<SystemTime>,
    worked: Option<SystemTime>,
    checked: Option<SystemTime>,
}

impl Last {
    fn any_recent(&self, now: SystemTime) -> bool {
        let latest = self.worked.max(self.checked);
        latest.is_some_and(|at| recent(at, now))
    }
}

impl Usage {
    pub(crate) fn now(&self) -> SystemTime {
        let now = SystemTime::now();
        #[cfg(feature = "test-seams")]
        let now = now + *self.later.lock().unwrap_or_else(|p| p.into_inner());
        now
    }

    /// Test seam: from here on the clock is `by` ahead of the real one.
    #[cfg(feature = "test-seams")]
    pub fn later(&self, by: std::time::Duration) {
        *self.later.lock().unwrap_or_else(|p| p.into_inner()) = by;
    }

    /// A request that came in at `came` and is done by now used `session`.
    /// Requests overlap, so one that came later may have been noted before.
    fn note(&self, session: &SessionId, how: Use, came: SystemTime) {
        let now = Some(self.now());
        let mut last = self.lock();
        let last = last.entry(session.clone()).or_default();
        match how {
            Use::Worked => {
                last.came = last.came.max(Some(came));
                last.worked = last.worked.max(now);
            }
            Use::Checked => last.checked = last.checked.max(now),
        }
    }

    /// Whether `session` was used, or made, within [`IN_USE_FOR`]. One that a
    /// person or an agent marked done is used by work alone, and only by what
    /// came after the mark: an agent checks a finished session too. A mark of
    /// the daemon's own says what kept the session from being closed, and a
    /// move is often what is missing. If it cannot be told, the session counts
    /// as used.
    pub(crate) fn in_use(&self, store: &Store, session: &SessionId) -> bool {
        self.used(store, session).unwrap_or(true)
    }

    fn used(&self, store: &Store, session: &SessionId) -> Result<bool> {
        let last = self.lock().get(session).copied().unwrap_or_default();
        let now = self.now();
        let mark = store.mark(session)?;
        if let Some(mark) = mark.filter(|m| m.by.kind != MarkByKind::Daemon) {
            let since = last.came.is_some_and(|at| at > mark.at);
            return Ok(since && last.worked.is_some_and(|at| recent(at, now)));
        }
        if last.any_recent(now) {
            return Ok(true);
        }
        Ok(store
            .session(session)?
            .is_some_and(|s| recent(s.created, now)))
    }

    /// The requests that still say something.
    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, Last>> {
        let now = self.now();
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        last.retain(|_, l| l.any_recent(now));
        last
    }
}

/// What a request did with a session.
#[derive(Clone, Copy)]
enum Use {
    /// It changed something there, or delivered from it.
    Worked,
    /// It asked whether something changed.
    Checked,
}

/// Notes who used which session, once the request that came in at `came` is
/// done; `reply` is what it answered, if it did not fail. Not before: a session
/// needs no other move while its publish runs, and none at all if the publish
/// closes it. The moves that waited for the use are due from here on.
pub(crate) fn note(srv: &Server<'_, '_>, p: &Params, came: SystemTime, reply: Option<&Value>) {
    let core = srv.core();
    let (sessions, how) = used_by(srv, p, reply);
    for session in &sessions {
        core.usage.note(session, how, came);
        if !core.usage.in_use(&core.store, session) {
            continue;
        }
        if let Err(e) = core.store.end_idle(session, SystemTime::now()) {
            tracing::warn!(session = %session, error = %e.message, "the moves that waited for this session are due, but still say that they wait");
        }
    }
}

/// The sessions that a request used, and how.
///
/// A request that only reads says nothing: the desktop app sends those for
/// every session there is. Nor does what the cli sends before a publish, the
/// checkpoint and the plan. If that ended the wait of the session's other moves,
/// the publish would find them due, and one that brings new dependencies keeps
/// the session from being closed.
fn used_by(srv: &Server<'_, '_>, p: &Params, reply: Option<&Value>) -> (Vec<SessionId>, Use) {
    let sessions = match p {
        Params::Sync(p) => srv.sync_session(p).into_iter().collect(),
        Params::Publish(p) => p.group.batches.iter().map(|b| b.session.clone()).collect(),
        Params::PublishExecute(p) => {
            let plan = srv.core().store.publish_plan(&p.plan).ok().flatten();
            plan.iter().flat_map(|plan| plan.sessions()).collect()
        }
        Params::Checkpoint(p) if p.reason == CheckpointReason::BeforePublish => Vec::new(),
        Params::Mark(p) if p.state == MarkState::Done => Vec::new(),
        Params::Merge(p) if p.dry_run => Vec::new(),
        Params::Add(_)
        | Params::Assign(_)
        | Params::Checkpoint(_)
        | Params::DepsPropose(_)
        | Params::Mark(_)
        | Params::Merge(_)
        | Params::PortsEnsure(_)
        | Params::PortsReassign(_)
        | Params::ResolveMove(_)
        | Params::Restore(_)
        | Params::SnapshotCreate(_) => session_of(p).into_iter().collect(),
        _ => Vec::new(),
    };
    let how = match p {
        Params::Sync(p) if p.check => Use::Checked,
        // An agent's hook sends one after every command, whatever that did.
        Params::Checkpoint(_) if !found_changes(reply) => Use::Checked,
        _ => Use::Worked,
    };
    (sessions, how)
}

fn found_changes(checkpoint: Option<&Value>) -> bool {
    let changed = checkpoint.and_then(|c| c["changed"].as_array());
    changed.is_some_and(|paths| !paths.is_empty())
}

/// `daemon_status.catch_up`: which checkouts of the configured repos the
/// catch-up pass leaves behind main, because nobody uses their session.
pub(crate) fn status(pending: &[RebasePending], fixed: &FixedBases, config: &Config) -> Value {
    let mut idle: BTreeMap<&SessionId, Vec<&RepoName>> = BTreeMap::new();
    for p in pending {
        let configured = config.repos.contains_key(&p.repo);
        if configured && strata_session::waits_for(p, fixed) == Some(SESSION_IDLE) {
            idle.entry(&p.session).or_default().push(&p.repo);
        }
    }
    let idle: Vec<Value> = idle
        .into_iter()
        .map(|(session, repos)| json!({ "session": session, "repos": repos }))
        .collect();
    json!({ "idle_after_secs": IN_USE_FOR.as_secs(), "idle": idle })
}

/// A time that is still to come is recent: the clock was set back.
fn recent(at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(at).map_or(true, |age| age < IN_USE_FOR)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A publish takes minutes, and an agent goes on working meanwhile.
    #[test]
    fn a_request_that_took_long_does_not_hide_a_later_one() {
        let usage = Usage::default();
        let session = SessionId::try_from("s-aaaaaaaa".to_owned()).unwrap();
        let later = usage.now();
        usage.note(&session, Use::Worked, later);
        usage.note(&session, Use::Worked, later - Duration::from_secs(1200));
        assert_eq!(usage.lock()[&session].came, Some(later));
    }
}
