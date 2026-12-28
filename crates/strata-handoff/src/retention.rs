//! Retention for handoff runs. The caller supplies a single clock reading and
//! a read-only session lookup; an error is never evidence of session removal.

use std::cmp::Reverse;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use strata_types::{Code, RunId, SessionId};

use crate::file::{invalid, read_bytes};
use crate::layout::handoff_dir;
use crate::storage::open_lock;
use crate::{HandoffFile, Layout, Manifest, Result, RunState, SCHEMA_VERSION, Timestamp, io_error};

pub const HANDOFF_KEEP_DAYS: u32 = 14;
pub const HANDOFF_KEEP_RUNS: usize = 50;
pub const HANDOFF_STALE_OPEN_DAYS: u32 = 30;

#[derive(Debug, Default)]
pub struct PruneOptions {
    /// A single target bypasses both retention thresholds, not the safety checks.
    pub run: Option<RunId>,
    pub older_than: Option<u32>,
    pub keep: Option<usize>,
    pub dry_run: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct PruneReport {
    pub pruned: Vec<RunId>,
    pub would_prune: Vec<RunId>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Serialize)]
pub struct Skipped {
    // Even an invalid directory name must be reportable in JSON.
    pub path: String,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Open,
    RunnerLocked,
    FlowActive,
    SessionExists,
    Retained,
    InvalidPath,
    NotDirectory,
    InvalidManifest,
    InvalidLock,
    ManifestLocked,
    ManifestChanged,
    SessionLookup,
    SessionUpdate,
    InvalidFlow,
    RemoveFailed,
}

impl PruneReport {
    /// Normal retention decisions don't merit a warning at every init.
    pub fn has_warnings(&self) -> bool {
        use SkipReason::*;
        self.skipped.iter().any(|s| {
            !matches!(
                s.reason,
                Open | RunnerLocked | FlowActive | SessionExists | Retained
            )
        })
    }

    fn skip(&mut self, path: &Path, reason: SkipReason) {
        self.skipped.push(Skipped {
            path: path.to_string_lossy().into_owned(),
            reason,
        });
    }
}

type Check<T> = std::result::Result<T, SkipReason>;

/// Scan only direct children of the configured handoff directory. A scan
/// error precedes any mutations. Individual unsafe or failed runs are
/// reported without losing the results for other runs.
pub fn prune(
    root: &Path,
    options: &PruneOptions,
    now: SystemTime,
    session_exists: impl Fn(&SessionId) -> Result<bool>,
) -> Result<PruneReport> {
    let parent = handoff_dir(root);
    let mut report = PruneReport::default();
    let entries = match fs::symlink_metadata(&parent) {
        Ok(meta) if meta.is_dir() => Some(fs::read_dir(&parent).map_err(io_error)?),
        Ok(_) => return Err(invalid("handoff_run", "expected a real handoff directory")),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(e)),
    };
    // Rank *all* valid closed runs, even those protected by a session or a
    // flow. Keep just the ranking keys, not every 256 KiB manifest.
    let mut runs = Vec::new();
    for entry in entries.into_iter().flatten() {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        // Compare the actual directory entry even on case-insensitive APFS.
        if options.run.as_ref().is_some_and(|id| name != id.as_str()) {
            continue;
        }
        let Ok(id) = RunId::try_from(name.to_string_lossy().into_owned()) else {
            report.skip(&entry.path(), SkipReason::InvalidPath);
            continue;
        };
        let run = Layout::new(root, id);
        match guarded_manifest(&run) {
            Ok(m) => runs.push((Reverse(close_time(&m)), run.run_id().clone())),
            Err(reason) => report.skip(&entry.path(), reason),
        }
    }
    if let Some(id) = &options.run
        && runs.is_empty()
        && report.skipped.is_empty()
    {
        report.skip(&parent.join(id.as_str()), SkipReason::InvalidPath);
    }
    runs.sort_unstable();
    for (index, (Reverse(closed), id)) in runs.into_iter().enumerate() {
        let run = Layout::new(root, id);
        let outside = closed.filter(|_| index >= options.keep.unwrap_or(HANDOFF_KEEP_RUNS));
        match prune_one(&run, options, now, outside, &session_exists) {
            Ok(()) if options.dry_run => report.would_prune.push(run.run_id().clone()),
            Ok(()) => report.pruned.push(run.run_id().clone()),
            Err(reason) => report.skip(run.run_dir(), reason),
        }
    }
    report.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(report)
}

// Layout comes only from a RunId parsed from one directory entry. Never
// follow a replacement link, or take a destination from the manifest. The
// typed read also checks BOTH the embedded run_id and the full root path.
fn check_directories(run: &Layout) -> Check<()> {
    for dir in [run.run_dir().parent().unwrap(), run.run_dir()] {
        if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return Err(SkipReason::NotDirectory);
        }
    }
    Ok(())
}

fn guarded_manifest(run: &Layout) -> Check<Manifest> {
    check_directories(run)?;
    run.read_manifest().map_err(|_| SkipReason::InvalidManifest)
}

fn close_time(m: &Manifest) -> Option<SystemTime> {
    match m.state {
        RunState::Closed => m.closed_at.map(|t| t.0),
        RunState::Open => None,
    }
}

fn older(now: SystemTime, then: SystemTime, days: u32) -> bool {
    now.duration_since(then)
        .is_ok_and(|age| age > Duration::from_secs(u64::from(days) * 86_400))
}

fn beyond_retention(
    m: &Manifest,
    options: &PruneOptions,
    now: SystemTime,
    outside: Option<SystemTime>,
) -> bool {
    if options.run.is_some() {
        return true;
    }
    // A previous rank cannot authorize deleting a run re-closed since the scan.
    if outside.is_some() && outside == close_time(m) {
        return true;
    }
    // Stale opens normally have no closed_at; measure from last activity.
    // A closed run missing its timestamp cannot be aged safely.
    let start = match (m.closed_at, m.state) {
        (Some(closed), _) => closed.0,
        (None, RunState::Open) => m.updated.0,
        (None, RunState::Closed) => return false,
    };
    let since = match (m.session_gone_at, &m.session) {
        (Some(gone), _) => start.max(gone.0),
        (None, None) => start,
        // Preview of a first observation: the clock would start right now.
        (None, Some(_)) => now,
    };
    older(
        now,
        since,
        options.older_than.unwrap_or(m.retention.keep_days),
    )
}

fn prune_one(
    run: &Layout,
    options: &PruneOptions,
    now: SystemTime,
    outside: Option<SystemTime>,
    session_exists: &impl Fn(&SessionId) -> Result<bool>,
) -> Check<()> {
    use SkipReason::*;
    let mut m = guarded_manifest(run)?;
    // Observe disappearance even while a fresh open run or a flow protects
    // this directory. Bookkeeping is not runner activity: preserve updated.
    if let Some(id) = &m.session {
        if session_exists(id).map_err(|_| SessionLookup)? {
            return Err(SessionExists);
        }
        if m.session_gone_at.is_none() && !options.dry_run {
            check_directories(run)?;
            m.session_gone_at = run
                .update_manifest(|current| {
                    if current.session.as_ref() != Some(id) {
                        return Err(invalid("handoff_run", "session changed during cleanup"));
                    }
                    current.session_gone_at.get_or_insert(Timestamp(now));
                    Ok(current.session_gone_at)
                })
                .map_err(|_| SessionUpdate)?;
        }
    }
    if m.state == RunState::Open && !older(now, m.updated.0, HANDOFF_STALE_OPEN_DAYS) {
        return Err(Open);
    }
    if !beyond_retention(&m, options, now, outside) {
        return Err(Retained);
    }

    // A first observation may have waited for another manifest writer. Do
    // not use a stale store answer or call out while holding file locks.
    if let Some(id) = &m.session
        && session_exists(id).map_err(|_| SessionLookup)?
    {
        return Err(SessionExists);
    }
    // Hold both locks through removal. Never wait behind a runner. A probe
    // with no existing lock file is free, and must not create one in a preview.
    check_directories(run)?;
    let _runner = check_flow(run, m.state, options.dry_run)?;
    let _writer = try_lock(&run.lock(), options.dry_run, ManifestLocked)?;
    if guarded_manifest(run)? != m {
        return Err(ManifestChanged);
    }
    if !options.dry_run {
        fs::remove_dir_all(run.run_dir()).map_err(|_| RemoveFailed)?;
    }
    Ok(())
}

fn try_lock(path: &Path, dry_run: bool, busy: SkipReason) -> Check<Option<File>> {
    let file = match open_lock(path, !dry_run) {
        Ok(file) => file,
        Err(e) if dry_run && e.code == Code::NoSuchPath => return Ok(None),
        Err(_) => return Err(SkipReason::InvalidLock),
    };
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => busy,
        TryLockError::Error(_) => SkipReason::InvalidLock,
    })?;
    Ok(Some(file))
}

// Read only the flow header, not the engine's private variables. Do not
// include file contents or parser diagnostics in the report.
#[derive(Deserialize)]
struct FlowHeader {
    schema_version: u64,
    run_id: RunId,
    state: String,
}

fn check_flow(run: &Layout, state: RunState, dry_run: bool) -> Check<Option<File>> {
    use SkipReason::*;
    match fs::symlink_metadata(run.flow()) {
        Ok(m) if m.is_dir() => (),
        Err(e) if e.kind() == ErrorKind::NotFound && state == RunState::Closed => return Ok(None),
        _ => return Err(InvalidFlow),
    }
    let lock = if state == RunState::Open {
        try_lock(&run.run_lock(), dry_run, RunnerLocked)?
    } else {
        None
    };
    let bytes = match read_bytes(
        &run.run_json(),
        Manifest::MAX_BYTES,
        "handoff_schema",
        "handoff_size",
    ) {
        Ok(bytes) => bytes,
        Err(e) if e.code == Code::NoSuchPath => return Ok(lock),
        Err(_) => return Err(InvalidFlow),
    };
    // Require an object: serde also accepts positional arrays for structs.
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(InvalidFlow);
    }
    let header: FlowHeader = serde_json::from_slice(&bytes).map_err(|_| InvalidFlow)?;
    if !matches!(
        header.schema_version,
        SCHEMA_VERSION | crate::EVIDENCE_SCHEMA
    ) || header.run_id != *run.run_id()
    {
        return Err(InvalidFlow);
    }
    match header.state.as_str() {
        "completed" | "failed" | "canceled" => Ok(lock),
        "waiting_human" | "parked" | "running" | "queued" => Err(FlowActive),
        _ => Err(InvalidFlow),
    }
}
