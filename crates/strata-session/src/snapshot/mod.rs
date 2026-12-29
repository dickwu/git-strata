//! Snapshots (session.md, "Snapshots"): one verified version of every repo
//! of a session, kept until it is released.
//!
//! The order is what protects. The store pins every base generation, then a
//! ref keeps every commit, then the tracked repos are checkpointed, then
//! every repo is read a second time, and only when both reads agree does the
//! manifest become visible. A capture that stops anywhere before that leaves
//! pins, and maybe refs, that the next sweep gives up (`release_if_due`).
//!
//! Every write here runs under the session queue, which the caller holds, so
//! no move, `add`, `rm` or checkpoint of strata's own runs meanwhile. What is
//! left to detect is an edit from outside. No repo lock is taken: like the
//! session pins (new-lock §2.3, §2.7), a snapshot ref is written under git's
//! own ref lock.

mod capture;
mod release;

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_deps::RepoWriteLock;
use strata_overlay::Tracker;
use strata_store::{Lifecycle, ReleaseReason, SessionRecord, SnapshotRecord, SnapshotRequest};
use strata_types::{
    Code, RepoName, SessionId, SnapshotCapture, SnapshotId, SnapshotRepo, StrataError,
    validate_mark_note,
};

use crate::seams::is_stop;
use crate::status::no_such_session;
use crate::{Result, Sessions};
use capture::Read;

pub(crate) use capture::Capture;

pub use release::{SnapshotRefState, SnapshotRelease};

/// Captures tried before a workspace that keeps changing is refused.
pub const SNAPSHOT_ATTEMPTS: u32 = 3;
/// The wait before the second attempt; it doubles for the next one.
pub(crate) const RETRY_AFTER: Duration = Duration::from_millis(100);

/// What a caller asks for.
#[derive(Clone, Debug)]
pub struct SnapshotAsk {
    pub session: SessionId,
    /// Refuse a session whose workspaces hold anything the manifest cannot
    /// name, such as local changes in an untracked sibling.
    pub strict: bool,
    pub note: Option<String>,
    /// How long the snapshot protects before the sweep gives it up.
    pub keep: Duration,
}

/// Scan state a caller lends, by repo. A repo without one starts cold.
pub type SnapshotTrackers<'t> = BTreeMap<RepoName, &'t mut Tracker>;

fn incomplete(session: &SessionId, repos: &BTreeMap<RepoName, Read>) -> Option<StrataError> {
    let left: BTreeMap<&RepoName, Value> = repos
        .iter()
        .filter(|(_, r)| !r.left_out.is_empty())
        .map(|(repo, r)| (repo, json!(r.uncaptured())))
        .collect();
    if left.is_empty() {
        return None;
    }
    let names: Vec<&str> = left.keys().map(|r| r.as_str()).collect();
    let message = format!(
        "a strict snapshot of session {session} would leave out content of {} (detail.uncaptured); without --strict it is taken and names what is missing, and local changes of an untracked repo are captured only in a session that tracks it",
        names.join(", ")
    );
    let detail = json!({ "reason": "snapshot_incomplete", "session": session, "uncaptured": left });
    Some(StrataError::new(Code::Dirty, message).with_detail(detail))
}

fn changing(session: &SessionId, changed: &BTreeMap<RepoName, Value>) -> StrataError {
    let names: Vec<&str> = changed.keys().map(|r| r.as_str()).collect();
    StrataError::new(
        Code::Busy,
        format!(
            "{} of session {session} kept changing while the snapshot was taken; stop what writes there and run it again",
            names.join(", ")
        ),
    )
    .with_detail(json!({
        "reason": "workspace_changing",
        "session": session,
        "attempts": SNAPSHOT_ATTEMPTS,
        "repos": changed,
    }))
}

impl Sessions<'_> {
    /// Take a snapshot of every repo of an active session. The caller holds
    /// the session queue. On success the record is `Ready` and its manifest
    /// is what both reads saw; on failure nothing of it stays protected, or,
    /// when a ref could not be deleted, the snapshot stays `Releasing` and
    /// `detail.snapshot_left` names it.
    pub fn take_snapshot(
        &self,
        ask: &SnapshotAsk,
        trackers: SnapshotTrackers<'_>,
    ) -> Result<SnapshotRecord> {
        self.refuse_if_shut_down()?;
        validate_mark_note(ask.note.as_deref())?;
        let seen = self.active_session(&ask.session, "a snapshot")?;
        let repos: Vec<RepoName> = seen.manifest.repos.keys().cloned().collect();
        self.locks.check_fence(&repos)?;
        let capture = Capture::prepare(self, &seen, trackers)?;
        if ask.strict {
            // Before the first write, so an ordinary refusal leaves nothing.
            let found = capture.survey()?;
            if let Some(e) = incomplete(&ask.session, &found) {
                return Err(e);
            }
        }
        let created = SystemTime::now();
        let request = SnapshotRequest {
            id: self.fresh_snapshot_id()?,
            session: ask.session.clone(),
            strict: ask.strict,
            note: ask.note.clone(),
            created,
            expires: created + ask.keep,
        };
        self.seams.hit("snapshot.begin", None)?;
        self.store.begin_snapshot(&request, &seen)?;
        match self.fill_snapshot(&request, &seen, &capture) {
            Ok(record) => Ok(record),
            Err(e) if is_stop(&e) => Err(e),
            Err(e) => Err(self.undo_snapshot(&request.id, e)),
        }
    }

    /// Everything after the pins are in the store.
    fn fill_snapshot(
        &self,
        request: &SnapshotRequest,
        seen: &SessionRecord,
        capture: &Capture<'_, '_>,
    ) -> Result<SnapshotRecord> {
        capture.create_refs(&request.id)?;
        let mut changed = BTreeMap::new();
        for attempt in 1..=SNAPSHOT_ATTEMPTS {
            if attempt > 1 {
                std::thread::sleep(RETRY_AFTER * 2u32.pow(attempt - 2));
            }
            self.refuse_if_shut_down()?;
            let started = SystemTime::now();
            let first = match capture.checkpoint(&request.id)? {
                Ok(first) => first,
                Err(moving) => {
                    changed = moving;
                    continue;
                }
            };
            if request.strict
                && let Some(e) = incomplete(&request.session, &first)
            {
                return Err(e);
            }
            self.seams.hit("snapshot.verify", None)?;
            changed = capture.verify(&request.id, &first)?;
            if changed.is_empty() {
                let window = SnapshotCapture {
                    started,
                    verified: SystemTime::now(),
                    attempts: attempt,
                };
                let repos: BTreeMap<RepoName, SnapshotRepo> = capture.manifest(first);
                self.refuse_if_shut_down()?;
                self.seams.hit("snapshot.finish", None)?;
                return self
                    .store
                    .finish_snapshot(&request.id, seen, &window, &repos);
            }
        }
        Err(changing(&request.session, &changed))
    }

    /// Give up a capture that failed with `e`. `e` stays the answer; what
    /// could not be undone is named beside it.
    fn undo_snapshot(&self, id: &SnapshotId, e: StrataError) -> StrataError {
        let left = match self.release_snapshot(id, ReleaseReason::Failed) {
            Ok(done) if done.pending.is_empty() => return e,
            Ok(done) => json!({ "snapshot": id, "pending": done.pending }),
            Err(undo) => json!({ "snapshot": id, "error": undo }),
        };
        let mut detail = match e.detail.clone() {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        detail.insert("snapshot_left".into(), left);
        StrataError {
            detail: Some(Value::Object(detail)),
            ..e
        }
    }

    /// The record of an active session, which `what` needs.
    pub(crate) fn active_session(&self, id: &SessionId, what: &str) -> Result<SessionRecord> {
        let rec = match self.store.session(id)? {
            Some(r) if r.lifecycle != Lifecycle::Removed => r,
            _ => return Err(no_such_session(id.as_str())),
        };
        match rec.lifecycle {
            Lifecycle::Active => Ok(rec),
            Lifecycle::Unknown => Err(StrataError::new(
                Code::Unknown,
                format!("session {id} is Unknown; see git-strata status --session {id}"),
            )
            .with_detail(json!({
                "reason": "session_unknown",
                "session": id,
                "scene": rec.scene,
            }))),
            other => {
                let lifecycle = format!("{other:?}").to_lowercase();
                Err(StrataError::new(
                    Code::InvalidInput,
                    format!("session {id} is {lifecycle}; {what} needs an active session"),
                )
                .with_detail(json!({
                    "reason": "lifecycle",
                    "session": id,
                    "lifecycle": lifecycle,
                })))
            }
        }
    }

    /// A random id no recorded snapshot has.
    fn fresh_snapshot_id(&self) -> Result<SnapshotId> {
        loop {
            let id = crate::sys::random_snapshot_id();
            if self.store.snapshot(&id)?.is_none() {
                return Ok(id);
            }
        }
    }
}
