//! Snapshots (store.md, "Schema v9"): the row of a capture, what it recorded
//! and the pins that keep its objects.
//!
//! A pin protects from the commit that inserts it to the commit that deletes
//! it, whatever the clock says. `begin_snapshot` pins what the workspace rows
//! name in the transaction that reads them, and every gc delete checks the
//! pins again in its own transaction, so neither can act on a stale answer.
//! The refs live in the repos' git directories: a pin row is written before
//! its ref is created and deleted after its ref is gone.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{
    BaseGen, CheckpointId, Code, CommitOid, RepoName, SessionId, Snapshot, SnapshotCapture,
    SnapshotId, SnapshotRepo, StrataError, validate_mark_note,
};

use crate::codec::{from_json, int, ns, parse, seq, time, to_json};
use crate::errors::{NOT_WRITTEN, bad_row, err, invalid_field, no_such_session, sql, sql_read};
use crate::rm_state::user_version;
use crate::sessions::{base_gen_id, load_session_by_id};
use crate::sql::{Connection, OptionalExtension, Row, SqlResult, params};
use crate::txn::Tx;
use crate::{Lifecycle, Result, SessionRecord, Store};

/// The schema version that has the snapshot tables.
pub(crate) const V9: i64 = 9;

/// No snapshot pins session `s`: its rows, checkpoints and blobs may go.
pub(crate) const SESSION_UNPINNED: &str =
    "NOT EXISTS (SELECT 1 FROM snapshot_pins sp WHERE sp.session = s.id)";

/// Where every snapshot ref lives: `refs/strata/snapshots/<id>`, in each
/// repo of the snapshot.
pub const SNAPSHOT_REF_PREFIX: &str = "refs/strata/snapshots/";

/// The ref that keeps a snapshot's commit in one repo.
pub fn snapshot_ref(id: &SnapshotId) -> String {
    format!("{SNAPSHOT_REF_PREFIX}{id}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotState {
    /// Pinned but not verified, so without a manifest. Only the request that
    /// opened it may finish it.
    Capturing,
    /// Verified: it has a manifest, and everything the manifest names is kept.
    Ready,
    /// Its refs are being deleted. The pins still protect.
    Releasing,
    /// Nothing is protected any more. The record stays until gc.
    Released,
}

/// Why a snapshot was given up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseReason {
    Dropped,
    Expired,
    /// The capture did not verify, or was refused or stopped.
    Failed,
    /// The daemon ended during the capture.
    Interrupted,
}

/// What a capture asks for. It never changes afterwards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRequest {
    pub id: SnapshotId,
    pub session: SessionId,
    pub strict: bool,
    pub note: Option<String>,
    pub created: SystemTime,
    pub expires: SystemTime,
}

/// What one repo of an unreleased snapshot keeps alive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotPin {
    pub base: BaseGen,
    /// Set when the capture verifies, and only for a tracked repo.
    pub checkpoint: Option<CheckpointId>,
    pub ref_name: String,
    pub oid: CommitOid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRecord {
    pub request: SnapshotRequest,
    pub state: SnapshotState,
    /// Set from `Releasing` on.
    pub reason: Option<ReleaseReason>,
    pub released: Option<SystemTime>,
    /// `None` until the capture verified, and for good if it never did.
    pub manifest: Option<Snapshot>,
    /// Empty once released.
    pub pins: BTreeMap<RepoName, SnapshotPin>,
}

impl SnapshotRecord {
    /// Past its time and waiting for the sweep. It still protects.
    pub fn is_expired(&self, now: SystemTime) -> bool {
        self.state == SnapshotState::Ready && self.request.expires <= now
    }

    /// What new work starting at `now` starts from. Refused for a snapshot
    /// that is not ready, and for one past its time: the sweep may take what
    /// it protects at any moment.
    pub fn startable(&self, now: SystemTime) -> Result<&Snapshot> {
        let id = &self.request.id;
        if self.is_expired(now) {
            return Err(err(
                Code::InvalidInput,
                format!("snapshot {id} has expired"),
                json!({ "reason": "snapshot_expired", "snapshot": id }),
            ));
        }
        match &self.manifest {
            Some(manifest) if self.state == SnapshotState::Ready => Ok(manifest),
            _ => Err(wrong_state(self, SnapshotState::Ready)),
        }
    }
}

/// An unfinished operation that may still need what a snapshot pins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SnapshotHold {
    /// A running or unknown publish of one of its checkpoints.
    Publish { id: u64, phase: String },
    /// An open or unknown move of one of its repos.
    Move {
        repo: RepoName,
        generation: u64,
        state: String,
    },
    /// Its session is Unknown.
    Session { lifecycle: String },
    /// A fork of it that is still being built.
    Fork { session: SessionId },
}

fn w(op: &'static str) -> impl Fn(crate::sql::Error) -> StrataError + Copy {
    move |e| sql(e, op, NOT_WRITTEN)
}

fn state_text(s: SnapshotState) -> &'static str {
    match s {
        SnapshotState::Capturing => "capturing",
        SnapshotState::Ready => "ready",
        SnapshotState::Releasing => "releasing",
        SnapshotState::Released => "released",
    }
}

fn state_of(s: &str) -> Result<SnapshotState> {
    Ok(match s {
        "capturing" => SnapshotState::Capturing,
        "ready" => SnapshotState::Ready,
        "releasing" => SnapshotState::Releasing,
        "released" => SnapshotState::Released,
        other => return Err(bad_row(format!("snapshots.state {other:?}"))),
    })
}

fn reason_text(r: ReleaseReason) -> &'static str {
    match r {
        ReleaseReason::Dropped => "dropped",
        ReleaseReason::Expired => "expired",
        ReleaseReason::Failed => "failed",
        ReleaseReason::Interrupted => "interrupted",
    }
}

fn reason_of(s: &str) -> Result<ReleaseReason> {
    Ok(match s {
        "dropped" => ReleaseReason::Dropped,
        "expired" => ReleaseReason::Expired,
        "failed" => ReleaseReason::Failed,
        "interrupted" => ReleaseReason::Interrupted,
        other => return Err(bad_row(format!("snapshots.release_reason {other:?}"))),
    })
}

/// `InvalidInput`, reason `no_such_snapshot`.
pub fn no_such_snapshot(id: &SnapshotId) -> StrataError {
    err(
        Code::InvalidInput,
        format!("no such snapshot: {id}"),
        json!({ "reason": "no_such_snapshot", "snapshot": id }),
    )
}

fn wrong_state(record: &SnapshotRecord, want: SnapshotState) -> StrataError {
    let (id, state) = (&record.request.id, state_text(record.state));
    err(
        Code::InvalidInput,
        format!("snapshot {id} is {state}, not {}", state_text(want)),
        json!({ "reason": "snapshot_state", "snapshot": id, "state": state }),
    )
}

// ---------------------------------------------------------------- reads

fn rows<T>(
    c: &Connection,
    q: &str,
    id: &str,
    f: impl FnMut(&Row) -> SqlResult<T>,
) -> Result<Vec<T>> {
    c.prepare(q)
        .map_err(sql_read)?
        .query_map([id], f)
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)
}

fn base_of(repo: &RepoName, tree: String, deps: String) -> Result<BaseGen> {
    Ok(BaseGen {
        repo: repo.clone(),
        tree: parse(tree, "tree")?,
        deps: parse(deps, "deps set id")?,
    })
}

fn load_pins(c: &Connection, id: &str) -> Result<BTreeMap<RepoName, SnapshotPin>> {
    type Pin = (String, String, String, Option<i64>, String, String);
    let q = "SELECT p.repo, g.tree, g.deps, p.checkpoint, p.ref_name, p.ref_oid FROM snapshot_pins p \
             JOIN base_gens g ON g.repo = p.repo AND g.id = p.base_gen WHERE p.snapshot = ?1 ORDER BY p.repo";
    let found: Vec<Pin> = rows(c, q, id, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })?;
    found
        .into_iter()
        .map(|(repo, tree, deps, checkpoint, ref_name, oid)| {
            let repo: RepoName = parse(repo, "repo")?;
            let pin = SnapshotPin {
                base: base_of(&repo, tree, deps)?,
                checkpoint: checkpoint.map(CheckpointId::from),
                ref_name,
                oid: parse(oid, "commit")?,
            };
            Ok((repo, pin))
        })
        .collect()
}

fn load_repos(c: &Connection, id: &str) -> Result<BTreeMap<RepoName, SnapshotRepo>> {
    type Repo = (
        String,
        i64,
        i64,
        String,
        String,
        String,
        Option<i64>,
        String,
        String,
    );
    let q = "SELECT repo, tracked, generation, head, base_tree, base_deps, checkpoint, uncaptured, deps \
             FROM snapshot_repos WHERE snapshot = ?1 ORDER BY repo";
    let found: Vec<Repo> = rows(c, q, id, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
            r.get(8)?,
        ))
    })?;
    found
        .into_iter()
        .map(
            |(repo, tracked, generation, head, tree, deps, checkpoint, uncaptured, facts)| {
                let repo: RepoName = parse(repo, "repo")?;
                let row = SnapshotRepo {
                    tracked: tracked == 1,
                    generation: seq(generation, "generation")?,
                    head: parse(head, "commit")?,
                    base: base_of(&repo, tree, deps)?,
                    checkpoint: checkpoint.map(CheckpointId::from),
                    uncaptured: from_json(&uncaptured, "snapshot_repos.uncaptured")?,
                    deps: from_json(&facts, "snapshot_repos.deps")?,
                };
                Ok((repo, row))
            },
        )
        .collect()
}

struct Head {
    id: String,
    session: String,
    state: String,
    strict: i64,
    note: Option<String>,
    created: i64,
    expires: i64,
    capture: (Option<i64>, Option<i64>, Option<i64>),
    reason: Option<String>,
    released: Option<i64>,
}

const HEAD_SQL: &str = "SELECT id, session, state, strict, note, created_ns, expires_ns, \
     scan_started_ns, verified_ns, attempts, release_reason, released_ns FROM snapshots";

fn head_row(r: &Row) -> SqlResult<Head> {
    Ok(Head {
        id: r.get(0)?,
        session: r.get(1)?,
        state: r.get(2)?,
        strict: r.get(3)?,
        note: r.get(4)?,
        created: r.get(5)?,
        expires: r.get(6)?,
        capture: (r.get(7)?, r.get(8)?, r.get(9)?),
        reason: r.get(10)?,
        released: r.get(11)?,
    })
}

fn load(c: &Connection, h: Head) -> Result<SnapshotRecord> {
    let request = SnapshotRequest {
        id: parse(h.id.clone(), "snapshot id")?,
        session: parse(h.session, "session id")?,
        strict: h.strict == 1,
        note: h.note,
        created: time(h.created),
        expires: time(h.expires),
    };
    let manifest = match h.capture {
        (Some(started), Some(verified), Some(attempts)) => Some(Snapshot {
            id: request.id.clone(),
            session: request.session.clone(),
            strict: request.strict,
            note: request.note.clone(),
            created: request.created,
            expires: request.expires,
            capture: SnapshotCapture {
                started: time(started),
                verified: time(verified),
                attempts: u32::try_from(attempts)
                    .map_err(|_| bad_row(format!("snapshots.attempts {attempts}")))?,
            },
            repos: load_repos(c, &h.id)?,
        }),
        _ => None,
    };
    Ok(SnapshotRecord {
        request,
        state: state_of(&h.state)?,
        reason: h.reason.as_deref().map(reason_of).transpose()?,
        released: h.released.map(time),
        manifest,
        pins: load_pins(c, &h.id)?,
    })
}

fn find(c: &Connection, id: &SnapshotId) -> Result<Option<SnapshotRecord>> {
    c.query_row(
        &format!("{HEAD_SQL} WHERE id = ?1"),
        [id.as_str()],
        head_row,
    )
    .optional()
    .map_err(sql_read)?
    .map(|h| load(c, h))
    .transpose()
}

pub(crate) fn existing(c: &Connection, id: &SnapshotId) -> Result<SnapshotRecord> {
    find(c, id)?.ok_or_else(|| no_such_snapshot(id))
}

/// The unfinished operations that may still need what `id` pins. An unknown
/// move counts only while its session exists: a removed one has no workspace
/// left to settle it with, and waiting for it would never end.
fn holds(c: &Connection, id: &SnapshotId) -> Result<Vec<SnapshotHold>> {
    let publishes: Vec<(i64, String)> = rows(
        c,
        "SELECT DISTINCT p.id, p.phase FROM snapshot_pins sp \
         JOIN publish_items i ON i.session = sp.session AND i.checkpoint = sp.checkpoint \
         JOIN publishes p ON p.id = i.publish \
         WHERE sp.snapshot = ?1 AND p.phase IN ('running', 'unknown') ORDER BY p.id",
        id.as_str(),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let moves: Vec<(String, i64, String)> = rows(
        c,
        "SELECT m.repo, m.n, m.state FROM snapshot_pins sp \
         JOIN move_intents m ON m.session = sp.session AND m.repo = sp.repo \
         JOIN sessions s ON s.id = sp.session \
         WHERE sp.snapshot = ?1 AND s.lifecycle <> 'removed' \
         AND m.state IN ('preparing', 'swapping', 'unknown') ORDER BY m.repo, m.n",
        id.as_str(),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let session: Vec<String> = rows(
        c,
        "SELECT s.lifecycle FROM snapshots x JOIN sessions s ON s.id = x.session \
         WHERE x.id = ?1 AND s.lifecycle = 'unknown'",
        id.as_str(),
        |r| r.get(0),
    )?;
    let publishes = publishes.into_iter().map(|(id, phase)| {
        Ok(SnapshotHold::Publish {
            id: seq(id, "publish id")?,
            phase,
        })
    });
    let moves = moves.into_iter().map(|(repo, n, state)| {
        Ok(SnapshotHold::Move {
            repo: parse(repo, "repo")?,
            generation: seq(n, "generation")?,
            state,
        })
    });
    let session = session
        .into_iter()
        .map(|lifecycle| Ok(SnapshotHold::Session { lifecycle }));
    let forks = crate::forks::being_built(c, id)?
        .into_iter()
        .map(|session| Ok(SnapshotHold::Fork { session }));
    publishes.chain(moves).chain(session).chain(forks).collect()
}

/// Released records past `cutoff` (none before schema v9).
pub(crate) fn released_before(c: &Connection, cutoff: i64) -> Result<Vec<String>> {
    if user_version(c)? < V9 {
        return Ok(Vec::new());
    }
    c.prepare("SELECT id FROM snapshots WHERE state = 'released' AND released_ns < ?1 ORDER BY id")
        .map_err(sql_read)?
        .query_map([cutoff], |r| r.get(0))
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)
}

// --------------------------------------------------------------- writes

/// The rows of an active session still say what `seen` says. A difference
/// means it moved, or changed its repos, since the caller read it.
fn check_unchanged(c: &Connection, seen: &SessionRecord) -> Result<()> {
    let id = &seen.manifest.id;
    let now = load_session_by_id(c, id)?.ok_or_else(|| no_such_session(id.as_str()))?;
    if now.lifecycle != Lifecycle::Active {
        return Err(err(
            Code::InvalidInput,
            format!("session {id} is not active"),
            json!({ "reason": "lifecycle", "session": id, "lifecycle": crate::codec::lifecycle_text(now.lifecycle) }),
        ));
    }
    let names: BTreeSet<&RepoName> = now
        .manifest
        .repos
        .keys()
        .chain(seen.manifest.repos.keys())
        .collect();
    let changed: Vec<&RepoName> = names
        .into_iter()
        .filter(|r| {
            now.manifest.repos.get(*r) != seen.manifest.repos.get(*r)
                || now.workspaces.get(*r) != seen.workspaces.get(*r)
        })
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    Err(err(
        Code::Busy,
        format!("the workspaces of session {id} changed during the capture"),
        json!({ "reason": "session_changed", "session": id, "repos": changed }),
    ))
}

fn insert_pin(
    c: &Connection,
    request: &SnapshotRequest,
    repo: &RepoName,
    base: &BaseGen,
    head: &CommitOid,
) -> Result<()> {
    const OP: &str = "begin_snapshot";
    let base_gen = base_gen_id(c, repo.as_str(), base.tree.as_str(), base.deps.as_str())
        .map_err(w(OP))?
        .ok_or_else(|| bad_row(format!("workspace base of {repo} has no base_gens row")))?;
    c.execute(
        "INSERT INTO snapshot_pins (snapshot, session, repo, base_gen, ref_name, ref_oid) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            request.id.as_str(),
            request.session.as_str(),
            repo.as_str(),
            base_gen,
            snapshot_ref(&request.id),
            head.as_str()
        ],
    )
    .map_err(w(OP))?;
    Ok(())
}

/// The manifest covers exactly the pinned repos, each at the pinned commit
/// and base and at the generation `seen` has, with a checkpoint for exactly
/// the tracked ones.
fn check_manifest(
    record: &SnapshotRecord,
    seen: &SessionRecord,
    repos: &BTreeMap<RepoName, SnapshotRepo>,
) -> Result<()> {
    let agrees = record.pins.keys().eq(repos.keys())
        && repos.iter().all(|(name, r)| {
            r.tracked == r.checkpoint.is_some()
                && record
                    .pins
                    .get(name)
                    .is_some_and(|p| p.base == r.base && p.oid == r.head)
                && seen
                    .workspaces
                    .get(name)
                    .is_some_and(|k| k.generation == r.generation)
                && seen
                    .manifest
                    .repos
                    .get(name)
                    .is_some_and(|k| k.tracked == r.tracked)
        });
    if agrees {
        return Ok(());
    }
    Err(err(
        Code::InvalidInput,
        format!(
            "the manifest of snapshot {} is not what it pinned",
            record.request.id
        ),
        json!({ "reason": "snapshot_manifest", "snapshot": record.request.id }),
    ))
}

fn insert_repo(
    c: &Connection,
    request: &SnapshotRequest,
    repo: &RepoName,
    r: &SnapshotRepo,
) -> Result<()> {
    const OP: &str = "finish_snapshot";
    let (id, checkpoint) = (request.id.as_str(), r.checkpoint.map(CheckpointId::get));
    if checkpoint.is_some() {
        c.execute(
            "UPDATE snapshot_pins SET checkpoint = ?3 WHERE snapshot = ?1 AND repo = ?2",
            params![id, repo.as_str(), checkpoint],
        )
        .map_err(w(OP))?;
    }
    c.execute(
        "INSERT INTO snapshot_repos (snapshot, session, repo, tracked, generation, head, base_tree, base_deps, checkpoint, uncaptured, deps) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id,
            request.session.as_str(),
            repo.as_str(),
            r.tracked,
            int(r.generation, "generation")?,
            r.head.as_str(),
            r.base.tree.as_str(),
            r.base.deps.as_str(),
            checkpoint,
            to_json(&r.uncaptured, "uncaptured")?,
            to_json(&r.deps, "deps")?
        ],
    )
    .map_err(w(OP))?;
    Ok(())
}

impl Store {
    /// Open a capture of the active session `seen` was read from: its row,
    /// and one pin per workspace on the base generation and commit that
    /// workspace has. The pins hold from this commit on, before any ref
    /// exists. The caller holds the session queue.
    pub fn begin_snapshot(
        &self,
        request: &SnapshotRequest,
        seen: &SessionRecord,
    ) -> Result<SnapshotRecord> {
        const OP: &str = "begin_snapshot";
        self.writable()?;
        validate_mark_note(request.note.as_deref())?;
        let (created, expires) = (
            ns(request.created, "created")?,
            ns(request.expires, "expires")?,
        );
        if expires <= created {
            return Err(invalid_field(
                "expires",
                "a snapshot must expire after it is created",
            ));
        }
        if request.session != seen.manifest.id || seen.manifest.repos.is_empty() {
            return Err(invalid_field(
                "session",
                "a snapshot needs the repos of its own session",
            ));
        }
        self.write(OP, |c| {
            check_unchanged(c, seen)?;
            c.execute(
                "INSERT INTO snapshots (id, session, state, strict, note, created_ns, expires_ns) VALUES (?1, ?2, 'capturing', ?3, ?4, ?5, ?6)",
                params![request.id.as_str(), request.session.as_str(), request.strict, request.note, created, expires],
            )
            .map_err(w(OP))?;
            for (repo, ws) in &seen.manifest.repos {
                insert_pin(c, request, repo, &ws.base, &ws.head)?;
            }
            Ok(Tx::Commit(existing(c, &request.id)?))
        })
    }

    /// Make a verified capture visible. The session's rows are compared with
    /// `seen` once more in the transaction that writes the manifest, so a
    /// manifest never names a generation the session had already left.
    pub fn finish_snapshot(
        &self,
        id: &SnapshotId,
        seen: &SessionRecord,
        capture: &SnapshotCapture,
        repos: &BTreeMap<RepoName, SnapshotRepo>,
    ) -> Result<SnapshotRecord> {
        const OP: &str = "finish_snapshot";
        let (started, verified) = (
            ns(capture.started, "started")?,
            ns(capture.verified, "verified")?,
        );
        self.write(OP, |c| {
            let record = existing(c, id)?;
            if record.state != SnapshotState::Capturing {
                return Err(wrong_state(&record, SnapshotState::Capturing));
            }
            check_unchanged(c, seen)?;
            check_manifest(&record, seen, repos)?;
            for (repo, r) in repos {
                insert_repo(c, &record.request, repo, r)?;
            }
            c.execute(
                "UPDATE snapshots SET state = 'ready', scan_started_ns = ?2, verified_ns = ?3, attempts = ?4 WHERE id = ?1",
                params![id.as_str(), started, verified, capture.attempts],
            )
            .map_err(w(OP))?;
            Ok(Tx::Commit(existing(c, id)?))
        })
    }

    /// Step one of giving a snapshot up: `Releasing`, with every pin still in
    /// place. The caller then deletes the refs and calls `finish_release`.
    /// One already on that way is returned as it is, with its first reason.
    /// A `Ready` one an unfinished operation may still need is `Busy`
    /// (`snapshot_held`); a capture nobody could use yet is not checked.
    pub fn begin_release(&self, id: &SnapshotId, reason: ReleaseReason) -> Result<SnapshotRecord> {
        const OP: &str = "begin_release";
        self.write(OP, |c| {
            let record = existing(c, id)?;
            match record.state {
                SnapshotState::Releasing | SnapshotState::Released => {
                    return Ok(Tx::Rollback(record));
                }
                SnapshotState::Ready => {
                    let held = holds(c, id)?;
                    if !held.is_empty() {
                        return Err(err(
                            Code::Busy,
                            format!("snapshot {id} is kept for an operation that has not finished"),
                            json!({ "reason": "snapshot_held", "snapshot": id, "held_by": held }),
                        ));
                    }
                }
                SnapshotState::Capturing => {}
            }
            c.execute(
                "UPDATE snapshots SET state = 'releasing', release_reason = ?2 WHERE id = ?1",
                params![id.as_str(), reason_text(reason)],
            )
            .map_err(w(OP))?;
            Ok(Tx::Commit(existing(c, id)?))
        })
    }

    /// Step two, once no ref of the snapshot is left: its pins go in one
    /// commit, and gc may take what only they kept. Repeating it is fine.
    pub fn finish_release(&self, id: &SnapshotId, at: SystemTime) -> Result<SnapshotRecord> {
        const OP: &str = "finish_release";
        let at_ns = ns(at, "at")?;
        self.write(OP, |c| {
            let record = existing(c, id)?;
            match record.state {
                SnapshotState::Released => return Ok(Tx::Rollback(record)),
                SnapshotState::Releasing => {}
                SnapshotState::Capturing | SnapshotState::Ready => {
                    return Err(wrong_state(&record, SnapshotState::Releasing));
                }
            }
            c.execute(
                "DELETE FROM snapshot_pins WHERE snapshot = ?1",
                [id.as_str()],
            )
            .map_err(w(OP))?;
            c.execute(
                "UPDATE snapshots SET state = 'released', released_ns = ?2 WHERE id = ?1",
                params![id.as_str(), at_ns],
            )
            .map_err(w(OP))?;
            Ok(Tx::Commit(existing(c, id)?))
        })
    }

    pub fn snapshot(&self, id: &SnapshotId) -> Result<Option<SnapshotRecord>> {
        self.read(|c| {
            if user_version(c)? < V9 {
                Ok(None)
            } else {
                find(c, id)
            }
        })
    }

    /// Newest first; `all` adds the released ones gc has not removed yet.
    pub fn snapshots(&self, session: Option<&SessionId>, all: bool) -> Result<Vec<SnapshotRecord>> {
        self.read(|c| {
            if user_version(c)? < V9 {
                return Ok(Vec::new());
            }
            let q = format!(
                "{HEAD_SQL} WHERE (?1 IS NULL OR session = ?1) AND (?2 = 1 OR state <> 'released') \
                 ORDER BY created_ns DESC, id"
            );
            let heads: Vec<Head> = c
                .prepare(&q)
                .map_err(sql_read)?
                .query_map(params![session.map(|s| s.as_str()), all], head_row)
                .map_err(sql_read)?
                .collect::<SqlResult<_>>()
                .map_err(sql_read)?;
            heads.into_iter().map(|h| load(c, h)).collect()
        })
    }

    /// What keeps `id` from being released now.
    pub fn snapshot_holds(&self, id: &SnapshotId) -> Result<Vec<SnapshotHold>> {
        self.read(|c| {
            if user_version(c)? < V9 {
                Ok(Vec::new())
            } else {
                holds(c, id)
            }
        })
    }
}
