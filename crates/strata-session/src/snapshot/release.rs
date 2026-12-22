//! Giving a snapshot up (session.md, "Snapshots"): `Releasing` in the store,
//! its refs, then `Released`. The pins protect until the last step, so one
//! that stops half way loses nothing and is finished by the next sweep.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::Serialize;
use strata_store::{ReleaseReason, SnapshotPin, SnapshotRecord, SnapshotState};
use strata_types::{CommitOid, RepoName, SessionId, SnapshotId, StrataError};

use crate::seams::is_stop;
use crate::{Result, Sessions};

/// What giving one snapshot up did.
#[derive(Clone, Debug)]
pub struct SnapshotRelease {
    pub record: SnapshotRecord,
    /// It was released before this call.
    pub already: bool,
    /// Repos whose ref could not be deleted, and why. While there is one the
    /// snapshot stays `Releasing` with every pin in place.
    pub pending: BTreeMap<RepoName, StrataError>,
    /// Refs at another commit than the snapshot's. strata did not put them
    /// there, so they stay.
    pub moved: BTreeMap<RepoName, CommitOid>,
    /// Commits that no ref of their repo contains any more.
    pub unreferenced: BTreeMap<RepoName, CommitOid>,
}

/// Where a snapshot's ref is now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SnapshotRefState {
    /// At the snapshot's commit, which it keeps.
    Held,
    Missing,
    Moved {
        actual: CommitOid,
    },
    /// The repo could not be asked.
    Unknown {
        error: StrataError,
    },
}

/// Why `record` goes at `now`. Every capture runs under its session's queue,
/// so for a caller holding that queue one still open has no capture any more:
/// its request, or its daemon, ended.
fn due(record: &SnapshotRecord, now: SystemTime) -> Option<ReleaseReason> {
    match record.state {
        SnapshotState::Capturing => Some(ReleaseReason::Interrupted),
        SnapshotState::Releasing => record.reason,
        SnapshotState::Ready | SnapshotState::Released => {
            record.is_expired(now).then_some(ReleaseReason::Expired)
        }
    }
}

impl Sessions<'_> {
    /// Give a snapshot up. The caller holds its session's queue. Repeating it
    /// is safe: it goes on where the last one stopped, and one released
    /// before is `already`. A snapshot an unfinished operation may still need
    /// is `Busy` (`snapshot_held`).
    pub fn release_snapshot(
        &self,
        id: &SnapshotId,
        reason: ReleaseReason,
    ) -> Result<SnapshotRelease> {
        let record = self.store.begin_release(id, reason)?;
        let mut out = SnapshotRelease {
            already: record.state == SnapshotState::Released,
            pending: BTreeMap::new(),
            moved: BTreeMap::new(),
            unreferenced: BTreeMap::new(),
            record,
        };
        if out.already {
            return Ok(out);
        }
        for (repo, pin) in &out.record.pins {
            let seam = self.seams.hit("snapshot.unref", Some(repo));
            match seam.and_then(|()| self.unref(repo, pin)) {
                Ok(None) => {}
                Ok(Some(at)) => {
                    out.moved.insert(repo.clone(), at);
                }
                Err(e) if is_stop(&e) => return Err(e),
                Err(e) => {
                    out.pending.insert(repo.clone(), e);
                    continue;
                }
            }
            // Also when the ref was gone before: a release that was cut off
            // after it deleted the ref has told nobody.
            let git = self.git(repo)?;
            if git.refs_containing(&pin.oid).is_ok_and(|r| r.is_empty()) {
                out.unreferenced.insert(repo.clone(), pin.oid.clone());
            }
        }
        if out.pending.is_empty() {
            self.seams.hit("snapshot.unpin", None)?;
            out.record = self.store.finish_release(id, SystemTime::now())?;
        }
        Ok(out)
    }

    /// Delete the ref while it is at the snapshot's commit. Where it is
    /// otherwise, or `None` when there is none any more.
    fn unref(&self, repo: &RepoName, pin: &SnapshotPin) -> Result<Option<CommitOid>> {
        self.refuse_if_shut_down()?;
        let git = self.git(repo)?;
        let at = git.read_ref(&pin.ref_name)?;
        if at.as_ref() != Some(&pin.oid) {
            return Ok(at);
        }
        crate::delete_ref_at(git, &pin.ref_name, &pin.oid)?;
        Ok(None)
    }

    /// What a sweep at `now` may have to give up, oldest first. A capture that
    /// is still running is listed too: only `release_if_due` can tell.
    pub fn due_snapshots(&self, now: SystemTime) -> Result<Vec<(SnapshotId, SessionId)>> {
        let mut found = self.store.snapshots(None, false)?;
        found.reverse();
        let due = found.into_iter().filter(|r| due(r, now).is_some());
        Ok(due.map(|r| (r.request.id, r.request.session)).collect())
    }

    /// Give `id` up if it expired, or if a capture or a release of it was cut
    /// off; `None` when nothing of that is so any more. The caller holds its
    /// session's queue. The daemon's sweep does this for every due snapshot,
    /// once when it starts serving and then before each hourly gc.
    pub fn release_if_due(
        &self,
        id: &SnapshotId,
        now: SystemTime,
    ) -> Result<Option<SnapshotRelease>> {
        match self.store.snapshot(id)?.and_then(|r| due(&r, now)) {
            Some(reason) => self.release_snapshot(id, reason).map(Some),
            None => Ok(None),
        }
    }

    /// Whether git still keeps what an unreleased snapshot names.
    pub fn snapshot_refs(&self, record: &SnapshotRecord) -> BTreeMap<RepoName, SnapshotRefState> {
        let state = |repo: &RepoName, pin: &SnapshotPin| -> Result<SnapshotRefState> {
            Ok(match self.git(repo)?.read_ref(&pin.ref_name)? {
                None => SnapshotRefState::Missing,
                Some(at) if at == pin.oid => SnapshotRefState::Held,
                Some(actual) => SnapshotRefState::Moved { actual },
            })
        };
        let pins = record.pins.iter();
        pins.map(|(repo, pin)| {
            let state =
                state(repo, pin).unwrap_or_else(|error| SnapshotRefState::Unknown { error });
            (repo.clone(), state)
        })
        .collect()
    }
}
