//! The snapshot RPCs and the sweep (daemon.md, "Snapshots"). `strata-session`
//! takes a snapshot and gives it up; this file adds the session queue, the
//! warm Trackers and the wire shapes.
//!
//! A reply is built from what the store recorded, so `snapshot_show` says and
//! warns about the same things as the `snapshot_create` before it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};
use strata_session::{SnapshotAsk, SnapshotRefState, SnapshotRelease, SnapshotTrackers};
use strata_store::{
    Lifecycle, ReleaseReason, SNAPSHOT_REF_PREFIX, SnapshotPin, SnapshotRecord, SnapshotState,
    no_such_snapshot,
};
use strata_types::{
    Code, CommitOid, DepsDrift, RepoName, RepoPath, Snapshot, SnapshotDeps, SnapshotId,
    StrataError, Uncaptured, UncapturedKind, serde_rfc3339,
};

use crate::handlers::{Trackers, json_of, writing};
use crate::rpc::{SnapshotCreateParams, SnapshotListParams};
use crate::startup::{Core, Daemon};
use crate::{Result, SNAPSHOT_KEEP, SNAPSHOT_TTL_S, locks};

/// How many paths the message of a warning names.
const NAMED_PATHS: usize = 3;

fn keep(ttl_s: Option<u64>) -> Result<Duration> {
    match ttl_s {
        None => Ok(SNAPSHOT_KEEP),
        Some(s) if SNAPSHOT_TTL_S.contains(&s) => Ok(Duration::from_secs(s)),
        Some(_) => {
            let (min, max) = (SNAPSHOT_TTL_S.start(), SNAPSHOT_TTL_S.end());
            let message = format!("ttl_s must be {min} to {max} seconds");
            Err(StrataError::new(Code::InvalidInput, message)
                .with_detail(json!({ "reason": "ttl", "min": min, "max": max })))
        }
    }
}

// ---- wire shapes -----------------------------------------------------------

fn time(t: SystemTime) -> Result<String> {
    serde_rfc3339::format(&t).map_err(|e| StrataError::new(Code::Unknown, e))
}

/// `ready` only while the snapshot may be used: past its expiry it reads
/// `expired`, although it protects until a sweep releases it.
fn state(r: &SnapshotRecord, now: SystemTime) -> Value {
    match r.is_expired(now) {
        true => json!("expired"),
        false => json_of(&r.state),
    }
}

/// The keys every reply has for a snapshot; one that does not apply is null.
fn head(r: &SnapshotRecord, now: SystemTime) -> Result<Value> {
    let q = &r.request;
    Ok(json!({
        "id": q.id,
        "session": q.session,
        "state": state(r, now),
        "strict": q.strict,
        "complete": r.manifest.as_ref().map(Snapshot::is_complete),
        "note": q.note,
        "created": time(q.created)?,
        "expires": time(q.expires)?,
        "reason": r.reason,
        "released": r.released.map(time).transpose()?,
    }))
}

/// One `snapshot_list` row.
fn row(r: &SnapshotRecord, now: SystemTime) -> Result<Value> {
    let repos: Vec<&RepoName> = match &r.manifest {
        Some(m) => m.repos.keys().collect(),
        None => r.pins.keys().collect(),
    };
    let mut row = head(r, now)?;
    row["repos"] = json!(repos);
    Ok(row)
}

fn repos_json(m: &Snapshot) -> Value {
    let repos = m.repos.iter().map(|(name, repo)| {
        let mut v = json_of(repo);
        v["deps"]["drift"] = json_of(&repo.deps.drift());
        (name.to_string(), v)
    });
    Value::Object(repos.collect())
}

/// `{snapshot, warnings}`, the reply of `snapshot_create` and `snapshot_show`.
/// `capture` and `repos` stay null until the capture verified.
fn detail(d: &Daemon<'_>, r: &SnapshotRecord) -> Result<Value> {
    let refs = d.sessions.snapshot_refs(r);
    let mut warnings: Vec<Value> = r.manifest.iter().flat_map(manifest_warnings).collect();
    let mut pins = Map::new();
    for (repo, pin) in &r.pins {
        let state = &refs[repo];
        if r.state == SnapshotState::Ready && *state != SnapshotRefState::Held {
            warnings.push(ref_warning(repo, pin, state));
        }
        let mut v = json_of(state);
        v["ref"] = json!(pin.ref_name);
        v["oid"] = json!(pin.oid);
        pins.insert(repo.to_string(), v);
    }
    let mut snapshot = head(r, SystemTime::now())?;
    snapshot["capture"] = json_of(&r.manifest.as_ref().map(|m| &m.capture));
    snapshot["repos"] = r.manifest.as_ref().map_or(Value::Null, repos_json);
    snapshot["pins"] = Value::Object(pins);
    snapshot["held_by"] = json_of(&d.core.store.snapshot_holds(&r.request.id)?);
    Ok(json!({ "snapshot": snapshot, "warnings": warnings }))
}

/// Why git may not keep what a ready snapshot pinned in `repo`, whose ref is in
/// `state`: gone from the commit, or not known.
fn ref_warning(repo: &RepoName, pin: &SnapshotPin, state: &SnapshotRefState) -> Value {
    let (name, oid) = (&pin.ref_name, &pin.oid);
    let (kind, message) = match state {
        SnapshotRefState::Unknown { error } => {
            let why = &error.message;
            let message = format!("{repo}: cannot tell whether {name} keeps {oid}: {why}");
            ("ref_unknown", message)
        }
        _ => ("ref_lost", format!("{repo}: {name} no longer keeps {oid}")),
    };
    json!({ "kind": kind, "repo": repo, "message": message })
}

/// What a reader of the manifest must not overlook.
fn manifest_warnings(m: &Snapshot) -> Vec<Value> {
    let repos = m.repos.iter();
    repos
        .flat_map(|(repo, r)| repo_warnings(repo, &r.uncaptured, &r.deps))
        .collect()
}

pub(crate) fn repo_warnings(
    repo: &RepoName,
    uncaptured: &[Uncaptured],
    deps: &SnapshotDeps,
) -> Vec<Value> {
    let mut found = left_out(repo, uncaptured, "the snapshot");
    let drift = deps.drift();
    if !drift.is_empty() {
        let message = drifted(repo, &drift);
        found.push(
            json!({ "kind": "deps_drift", "repo": repo, "drift": drift, "message": message }),
        );
    }
    found
}

/// The first [`NAMED_PATHS`] of `count` paths.
pub(crate) fn named(paths: &[RepoPath], count: u64) -> String {
    let named = paths.iter().take(NAMED_PATHS).map(|p| p.as_str());
    let named = named.collect::<Vec<_>>();
    let more = if count > named.len() as u64 {
        ", ..."
    } else {
        ""
    };
    format!("{}{more}", named.join(", "))
}

/// A warning for each kind of content of `repo` that `what` leaves out.
pub(crate) fn left_out(repo: &RepoName, uncaptured: &[Uncaptured], what: &str) -> Vec<Value> {
    let row = |u: &Uncaptured| {
        let message = left_out_message(repo, u, what);
        json!({ "kind": "uncaptured", "repo": repo, "what": u.kind, "count": u.count, "message": message })
    };
    uncaptured.iter().map(row).collect()
}

/// What [`left_out`] says of one kind of content.
pub(crate) fn left_out_message(repo: &RepoName, u: &Uncaptured, what: &str) -> String {
    let content = match u.kind {
        UncapturedKind::UntrackedChanges => "local changes of this untracked repo",
        UncapturedKind::EmbeddedRepos => "embedded repositories",
        UncapturedKind::SpecialFiles => "sockets, FIFOs and devices",
        UncapturedKind::ModeBits => "setuid, setgid and sticky bits",
        UncapturedKind::SeedFiles => "seed files that git does not ignore",
        UncapturedKind::Hidden => "changed files that an ignore rule or a nested repository hides",
    };
    let (count, list) = (u.count, named(&u.paths, u.count));
    format!("{repo}: {what} leaves out {content} ({count}): {list}")
}

fn drifted(repo: &RepoName, drift: &[DepsDrift]) -> String {
    let what = drift.iter().map(|d| match d {
        DepsDrift::Inputs => "the install inputs",
        DepsDrift::Platform => "the platform",
        DepsDrift::Toolchain => "the toolchain version",
        DepsDrift::ToolchainUnknown => "the toolchain version (none was reported)",
        DepsDrift::Config => "the repo's deps settings",
    });
    let what = what.collect::<Vec<_>>().join(", ");
    format!("{repo}: its sealed dependency set does not match {what}")
}

/// What one release did: the reply of `snapshot_drop`, a row of the sweep.
/// `releasing` with something `pending` means that the next sweep goes on.
fn released(r: &SnapshotRelease) -> Value {
    let pending = r.pending.iter();
    let pending = pending.map(|(repo, error)| json!({ "repo": repo, "error": error }));
    let moved = r.moved.iter();
    let moved = moved.map(|(repo, oid)| json!({ "repo": repo, "oid": oid }));
    let gone = r.unreferenced.iter();
    let gone = gone
        .map(|(repo, oid)| json!({ "kind": "base_rev_unreferenced", "repo": repo, "oid": oid }));
    json!({
        "snapshot": r.record.request.id,
        "session": r.record.request.session,
        "state": r.record.state,
        "reason": r.record.reason,
        "already": r.already,
        "pending": pending.collect::<Vec<_>>(),
        "moved": moved.collect::<Vec<_>>(),
        "base_rev_unreferenced": gone.collect::<Vec<_>>(),
    })
}

/// For `rm`: the snapshots that keep `oid`, the local base of a removed
/// session, when `refs` (every ref that contains it) are theirs alone. The
/// commit goes with the last of them, and nobody is asked then.
pub(crate) fn only_keepers(
    core: &Core,
    repo: &RepoName,
    oid: &CommitOid,
    refs: &[String],
) -> Option<Value> {
    let ids = refs.iter().map(|name| {
        let id = name.strip_prefix(SNAPSHOT_REF_PREFIX)?;
        SnapshotId::try_from(id.to_owned()).ok()
    });
    let ids: Vec<SnapshotId> = ids.collect::<Option<_>>()?;
    if ids.is_empty() {
        return None;
    }
    let now = SystemTime::now();
    let rows = ids.iter().map(|id| {
        let record = core.store.snapshot(id).ok().flatten();
        let state = record.as_ref().map(|r| state(r, now));
        // What a cut-off capture or release left goes with the next sweep.
        let lasts = record.filter(|r| r.state == SnapshotState::Ready);
        let expires = lasts.and_then(|r| time(r.request.expires).ok());
        json!({ "snapshot": id, "state": state, "expires": expires })
    });
    let rows: Vec<Value> = rows.collect();
    Some(json!({ "kind": "base_rev_snapshot_only", "repo": repo, "oid": oid, "snapshots": rows }))
}

// ---- methods ---------------------------------------------------------------

/// Take the snapshot that `ask` describes, with the warm Trackers of its
/// session. The caller holds the session's queue.
pub(crate) fn take(
    d: &Daemon<'_>,
    trackers: &Trackers<'_>,
    ask: &SnapshotAsk,
) -> Result<SnapshotRecord> {
    let take = |lent: SnapshotTrackers<'_>| {
        writing();
        d.sessions.take_snapshot(ask, lent)
    };
    match d.core.store.session(&ask.session)? {
        Some(s) if s.lifecycle == Lifecycle::Active => trackers.lend(&s.manifest, take),
        // Refused in there; a Tracker would outlive the workspace.
        _ => take(SnapshotTrackers::new()),
    }
}

pub(crate) fn create(
    d: &Daemon<'_>,
    trackers: &Trackers<'_>,
    p: &SnapshotCreateParams,
) -> Result<Value> {
    let ask = SnapshotAsk {
        session: p.session.clone(),
        strict: p.strict,
        note: p.note.clone(),
        keep: keep(p.ttl_s)?,
    };
    let locks = &d.core.locks;
    locks.with_sessions(std::slice::from_ref(&p.session), || {
        let record = take(d, trackers, &ask)?;
        detail(d, &record)
    })
}

pub(crate) fn show(d: &Daemon<'_>, id: &SnapshotId) -> Result<Value> {
    let record = d.core.store.snapshot(id)?;
    detail(d, &record.ok_or_else(|| no_such_snapshot(id))?)
}

pub(crate) fn list(core: &Core, p: &SnapshotListParams) -> Result<Value> {
    let now = SystemTime::now();
    let found = core.store.snapshots(p.session.as_ref(), p.all)?;
    let rows: Result<Vec<Value>> = found.iter().map(|r| row(r, now)).collect();
    Ok(json!({ "snapshots": rows? }))
}

pub(crate) fn release(d: &Daemon<'_>, id: &SnapshotId) -> Result<Value> {
    let record = d.core.store.snapshot(id)?;
    let session = record.ok_or_else(|| no_such_snapshot(id))?.request.session;
    locks::request_session(session.clone());
    let locks = &d.core.locks;
    locks.with_sessions(std::slice::from_ref(&session), || {
        writing();
        let done = d.sessions.release_snapshot(id, ReleaseReason::Dropped)?;
        Ok(released(&done))
    })
}

// ---- the sweep -------------------------------------------------------------

/// Nobody waits for the reply of a sweep, so what a human must know goes to
/// the daemon's log. The hourly sweep finds the same again while a repo is
/// `pending`, so each line is said once per daemon. The log is an `eprintln!`,
/// which panics when it cannot be written; the sweep goes on without it.
fn tell(core: &Core, line: &str) {
    let _ = guarded(|| Ok(core.warnings.alert_first(line, line)));
}

fn tell_released(core: &Core, r: &SnapshotRelease) {
    let id = &r.record.request.id;
    let unreferenced = r.unreferenced.iter().map(|(repo, oid)| {
        format!(
            "snapshot {id} no longer keeps {oid} in {repo}, and no other ref does: \
             to keep the commit, run git branch NAME {oid} there before git prunes it"
        )
    });
    let moved = r.moved.iter().map(|(repo, at)| {
        format!("the ref of snapshot {id} in {repo} was moved to {at} by something else and stays")
    });
    let pending = r.pending.iter().map(|(repo, e)| {
        let why = &e.message;
        format!("snapshot {id} is not released yet: {repo}: {why}")
    });
    for line in unreferenced.chain(moved).chain(pending) {
        tell(core, &line);
    }
}

/// `f`, with a panic in it as its error: a bug that one snapshot meets does not
/// keep the next one from ending.
pub(crate) fn guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        let e = StrataError::new(Code::Unknown, "it panicked");
        Err(e.with_detail(json!({ "reason": "panicked" })))
    })
}

/// [`sweep`] now, for the reconcile thread. That thread also runs the hourly
/// gc, so it has to outlive a panic that no guard in [`sweep`] catches.
pub(crate) fn sweep_pass(d: &Daemon<'_>) -> Value {
    catch_unwind(AssertUnwindSafe(|| sweep(d, SystemTime::now())))
        .unwrap_or_else(|_| json!({ "panicked": true }))
}

/// Give up every snapshot due at `now` (tests pass a later clock): expired
/// ones, and what a cut-off capture or release left. A session whose queue is
/// taken is skipped, and so is a snapshot an unfinished operation holds; the
/// next pass sees both again.
pub fn sweep(d: &Daemon<'_>, now: SystemTime) -> Value {
    let core = d.core;
    let _catalog = core.admit();
    let (mut done, mut skipped, mut failed) = (Vec::new(), Vec::new(), Vec::new());
    let due = guarded(|| d.sessions.due_snapshots(now)).unwrap_or_else(|e| {
        let why = &e.message;
        let line = format!("the snapshot sweep cannot list the snapshots: {why}");
        tell(core, &line);
        failed.push(json!({ "error": e }));
        Vec::new()
    });
    for (id, session) in due {
        if core.locks.is_shut_down() || core.drain.drain_requested() {
            break;
        }
        let swept = core.locks.try_session(&session, "snapshot_sweep", || {
            guarded(|| d.sessions.release_if_due(&id, now))
        });
        match swept {
            None => {
                let holder = core.locks.in_flight(&session);
                skipped.push(json!({ "snapshot": id, "session": session, "holder": holder }));
            }
            Some(Ok(None)) => {}
            Some(Ok(Some(r))) => {
                tell_released(core, &r);
                let list = if r.pending.is_empty() {
                    &mut done
                } else {
                    &mut failed
                };
                list.push(released(&r));
            }
            Some(Err(e)) if e.code == Code::Busy => {
                skipped.push(json!({ "snapshot": id, "session": session, "error": e }));
            }
            Some(Err(e)) => {
                let why = &e.message;
                tell(core, &format!("snapshot {id} is not released yet: {why}"));
                failed.push(json!({ "snapshot": id, "session": session, "error": e }));
            }
        }
    }
    json!({ "released": done, "skipped": skipped, "failed": failed })
}
