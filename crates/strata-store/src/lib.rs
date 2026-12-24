//! strata-store: SQLite-format metadata (engine: Turso, see `sql`) plus a content-addressed BLAKE3 blob store
//! (docs/modules/store.md). One writer process per `<root>` (the daemon);
//! read-only handles for the CLI and for doctor.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::SystemTime;

use crate::sql::Connection;
use serde::{Deserialize, Serialize};
use strata_types::{
    Action, BaseGen, BlobId, CheckpointId, CheckpointReason, CommitOid, DepsSet, DepsSetId,
    ProposalId, ReleaseGroup, RepoName, RepoPath, SessionId, SessionManifest, StrataError, TreeOid,
};

mod main_sync;
pub use main_sync::{DepsAuto, DepsAutoState, RepoFetch, SyncReportRow};

mod archive;
mod archive_move;
mod blob;
mod checkpoints;
mod claims;
mod close_guard;
mod codec;
mod compact;
mod copy;
mod cursor;
mod deps;
mod devports;
mod errors;
mod forks;
mod gate;
mod gc;
mod gens;
mod history;
mod marks;
mod merges;
mod move_activity;
mod open;
mod overlay_refs;
mod pace;
mod plans;
mod purge;
mod records;
mod retire;
mod rm_state;
mod schema;
mod seams;
mod session_rows;
mod sessions;
mod shard;
mod snapshots;
#[doc(hidden)]
pub mod sql;
mod txn;
#[cfg(feature = "test-seams")]
mod vfs;
mod writer;

pub use archive::{
    ArchiveBatchReport, ArchiveConfig, ArchiveFailure, ArchiveShardInfo, ArchiveStats,
    ArchivedSessionSummary,
};
pub use close_guard::{IfUnchanged, PendingKey};
pub use cursor::CursorScope;
pub use devports::{DEV_PORT_BLOCK, DevPortLease, DevPortsPolicy, Probe, bind_probe};
pub use forks::{FixedBases, ForkRecord, ForkRepo, ForkState, not_a_fork};
pub use history::{HistoryFilter, HistoryPage, HistorySession, HistoryState, ReasonKind};
pub use merges::{MergeProgress, MergeRecord, MergeRepo, MergeStep};
pub use move_activity::{ActivityScope, MoveActivity, MoveActivityPolicy, MoveBaseline};
pub use open::{StoreOpenEvent, StoreOpenStage};
pub use plans::no_such_plan;
pub use purge::{DEFAULT_PURGE_STEP, PurgeLimit};
pub use rm_state::{
    PendingChange, PendingSource, RebasePending, ReplayPlan, RmAttempt, RmOutcome, SESSION_IDLE,
};
#[cfg(feature = "test-seams")]
pub use seams::{Seam, SyncCounts};
pub use snapshots::{
    ReleaseReason, SNAPSHOT_REF_PREFIX, SnapshotHold, SnapshotPin, SnapshotRecord, SnapshotRequest,
    SnapshotState, no_such_snapshot, snapshot_ref,
};
pub use writer::{WriterHold, WriterStatus};

pub type Result<T> = std::result::Result<T, StrataError>;

/// Asked again and again during a long background step; `true` ends it early.
pub type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

/// The store handle. `Send + Sync`; share it behind an `Arc`.
pub struct Store {
    pub(crate) root: PathBuf,
    /// `realpath(root)`, used for every rooted apfs call.
    pub(crate) real_root: PathBuf,
    pub(crate) read_only: bool,
    /// The writer connection (read-only handles: a query-only connection).
    pub(crate) db: Mutex<Connection>,
    pub(crate) waiters: pace::Waiters,
    /// Commits of this handle (`Store::write`), counted under L2.
    pub(crate) commits: AtomicU64,
    pub(crate) readers: Mutex<Vec<Connection>>,
    /// Counts the reader connections that are out of the pool.
    pub(crate) gate: gate::ReaderGate,
    /// L1: the flock on `store/LOCK`, held for the life of the handle.
    #[allow(dead_code)]
    pub(crate) writer_lock: Option<File>,
    /// L3: `put` holds it shared from dedup check to row commit; gc's
    /// unlink pass holds it exclusive.
    pub(crate) blob_gate: RwLock<()>,
    pub(crate) gc_running: Mutex<()>,
    /// Held by a gc for its whole run and by the archiver for one session:
    /// both delete the rows of removed sessions.
    pub(crate) moving: Mutex<()>,
    /// Sessions the archiver could not move, which it tries last.
    pub(crate) unmoved: Mutex<HashSet<String>>,
    /// One `maybe_compact_hot` at a time.
    pub(crate) compacting: Mutex<()>,
    pub(crate) purge: purge::Purge,
    pub(crate) poisoned: AtomicBool,
    pub(crate) seams: seams::Seams,
    /// How new dev-port leases are chosen (the daemon sets it from config).
    pub(crate) dev_ports: Mutex<Option<std::sync::Arc<devports::DevPortsPolicy>>>,
    /// Who has `db`, for whoever may not wait for it (`Store::writer_status`).
    pub(crate) writer: writer::Writer,
    /// On-demand LRU read-only pool for archive shards (empty on open).
    pub(crate) archives: shard::ArchivePool,
    /// A read-only handle's shared flock on `store/READERS`. The last field:
    /// it is released after every connection above is closed.
    #[allow(dead_code)]
    pub(crate) readers_lock: Option<gate::ReadersLock>,
}

impl Store {
    /// Conservative hot-add guard, including retained manifests/generations.
    /// No daemon request can create rows for a name absent from its catalog.
    pub fn repo_has_state(&self, repo: &RepoName) -> Result<bool> {
        self.read(|c| {
            let count: i64 = c.query_row("SELECT EXISTS(SELECT 1 FROM workspaces w JOIN sessions s ON s.id=w.session WHERE w.repo=?1 AND s.lifecycle <> 'removed') OR EXISTS(SELECT 1 FROM publish_items i JOIN publishes p ON p.id=i.publish WHERE i.repo=?1 AND p.phase <> 'done') OR EXISTS(SELECT 1 FROM rebase_pending WHERE repo=?1) OR EXISTS(SELECT 1 FROM deps_proposals WHERE repo=?1 AND state IN ('pending','awaiting_publish')) OR EXISTS(SELECT 1 FROM base_trees WHERE repo=?1) OR EXISTS(SELECT 1 FROM base_gens WHERE repo=?1)", [repo.as_str()], |r| r.get(0)).map_err(crate::errors::sql_read)?;
            Ok(count != 0)
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    pub(crate) fn store_dir(&self) -> PathBuf {
        self.real_root.join("store")
    }

    /// `bases/<repo>/<tree>/<deps>/`
    pub fn base_dir(&self, g: &BaseGen) -> PathBuf {
        self.root
            .join("bases")
            .join(g.repo.as_str())
            .join(g.tree.as_str())
            .join(g.deps.as_str())
    }

    /// `deps/<repo>/<deps>/`
    pub fn deps_dir(&self, repo: &RepoName, id: &DepsSetId) -> PathBuf {
        self.root.join("deps").join(repo.as_str()).join(id.as_str())
    }

    /// `deps/<repo>/.staging/<attempt>/`
    pub fn deps_staging_dir(&self, repo: &RepoName, attempt: u64) -> PathBuf {
        self.root
            .join("deps")
            .join(repo.as_str())
            .join(".staging")
            .join(attempt.to_string())
    }
}

#[cfg(feature = "test-seams")]
impl Store {
    /// Mark the writer poisoned, as an uncertain COMMIT would (callers'
    /// tests of what follows poisoning).
    pub fn poison_for_test(&self) {
        self.poisoned.store(true, Ordering::SeqCst);
    }

    pub fn arm(&self, seam: Seam) {
        self.seams.arm(seam)
    }

    pub fn wait_paused(&self) {
        self.seams.wait_paused()
    }

    pub fn release(&self) {
        self.seams.release()
    }

    pub fn sync_counts(&self) -> SyncCounts {
        let db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        db.path()
            .map_or_else(|| self.seams.counts(), |p| self.wal_syncs(Path::new(p)))
    }

    /// `sync_counts` with the WAL syncs of the database at `path`.
    pub fn wal_syncs(&self, path: &Path) -> SyncCounts {
        let v = vfs::counters(&path.to_string_lossy());
        SyncCounts {
            wal_full: v.wal_full.load(Ordering::SeqCst),
            wal_normal: v.wal_normal.load(Ordering::SeqCst),
            ..self.seams.counts()
        }
    }

    /// Reads of `store.db` and its WAL so far, by any connection of this
    /// process.
    pub fn db_reads(&self) -> u64 {
        let v = vfs::counters(&self.db_path().to_string_lossy());
        v.reads.load(Ordering::SeqCst)
    }

    /// Threads that wait for the writer connection.
    pub fn waiting_writers(&self) -> usize {
        self.waiters.count()
    }

    /// Arm a seam for the next `Store::open` on this thread. Needed for
    /// `InitBeforeRename`, which fires while the store is being created and
    /// no `Store` exists yet to call `arm` on.
    pub fn arm_next_open(seam: Seam) {
        seams::arm_next_open(seam)
    }

    /// Read back one pragma (as text) from the writer connection
    /// (`writer = true`) or a pooled reader connection.
    pub fn debug_pragma(&self, writer: bool, name: &str) -> Result<String> {
        let q = |c: &Connection| -> Result<String> {
            c.query_row(&format!("PRAGMA {name}"), [], |r| {
                let v: crate::sql::Value = r.get(0)?;
                Ok(match v {
                    crate::sql::Value::Integer(i) => i.to_string(),
                    crate::sql::Value::Text(t) => t,
                    other => format!("{other:?}"),
                })
            })
            .map_err(errors::sql_read)
        };
        if writer {
            q(&self.db.lock().unwrap_or_else(|p| p.into_inner()))
        } else {
            let r = self.reader()?;
            q(&r)
        }
    }
}

// ---------------------------------------------------------------- types

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lifecycle {
    Creating,
    Active,
    Removing,
    Removed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Health {
    Ok,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRecord {
    pub manifest: SessionManifest,
    pub lifecycle: Lifecycle,
    pub created: SystemTime,
    pub removed: Option<SystemTime>,
    pub phase: Option<String>,
    pub scene: Option<serde_json::Value>,
    pub workspaces: BTreeMap<RepoName, WorkspaceRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub generation: u64,
    pub health: Health,
    pub scene: Option<serde_json::Value>,
    pub conflicts: Vec<RepoPath>,
    /// Active subset of this generation's immutable move history.
    pub retained_generated: Vec<strata_types::RetainedGenerated>,
    pub seeds: Vec<SeedRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedRow {
    pub path: RepoPath,
    pub source: PathBuf,
    pub link: Option<PathBuf>,
    pub size: u64,
    pub source_mtime: SystemTime,
    pub copied: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveIntent {
    pub session: SessionId,
    pub repo: RepoName,
    pub n: u64,
    pub to: BaseGen,
    pub head: CommitOid,
    pub staging: PathBuf,
    pub phase: Option<String>,
    pub state: MoveState,
    pub conflicts: Option<Vec<RepoPath>>,
    pub old_tree: Option<PathBuf>,
    pub started: SystemTime,
    pub ended: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoveState {
    Preparing,
    Swapping,
    Done,
    Refused,
    Abandoned,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttemptKind {
    Adopt,
    Build,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttemptState {
    Running,
    Sealed,
    Failed,
    Refused,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepsAttempt {
    pub id: u64,
    pub repo: RepoName,
    pub set: DepsSetId,
    pub kind: AttemptKind,
    pub state: AttemptState,
    pub staging: PathBuf,
    pub pid: Option<i32>,
    pub started: SystemTime,
    pub ended: Option<SystemTime>,
    pub error: Option<StrataError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DepsOrigin {
    Adopt,
    Build,
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepsSetRecord {
    pub set: DepsSet,
    pub origin: DepsOrigin,
    pub sealed: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewProposal {
    pub repo: RepoName,
    pub origin: Option<SessionId>,
    pub from: DepsSetId,
    pub from_inputs: String,
    pub from_head: Option<CommitOid>,
    pub to: DepsSetId,
    pub to_inputs: String,
    pub tree: Option<TreeOid>,
    pub head: Option<CommitOid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalRecord {
    pub id: ProposalId,
    pub repo: RepoName,
    pub origin: Option<SessionId>,
    pub from: DepsSetId,
    pub from_inputs: String,
    pub from_head: Option<CommitOid>,
    pub to: DepsSetId,
    pub to_inputs: String,
    pub tree: Option<TreeOid>,
    pub head: Option<CommitOid>,
    pub status: ProposalStatus,
    pub superseded_by: Option<ProposalId>,
    pub created: SystemTime,
    pub updated: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProposalStatus {
    AwaitingPublish,
    Pending,
    Applied,
    Superseded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalDecision {
    Applied,
    Superseded { by: ProposalId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepsMain {
    pub repo: RepoName,
    pub tree: TreeOid,
    pub head: CommitOid,
    pub inputs_hash: String,
    pub set: DepsSetId,
    pub observed: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub id: CheckpointId,
    pub repo: RepoName,
    pub base: BaseGen,
    pub at: SystemTime,
    pub reason: CheckpointReason,
    pub entries: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishRecord {
    pub message: Option<String>,
    pub group: ReleaseGroup,
    pub phase: PublishPhase,
    pub started: SystemTime,
    pub ended: Option<SystemTime>,
    pub outcome: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PublishPhase {
    Running,
    Done,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefChange {
    pub at: SystemTime,
    pub repo: RepoName,
    pub op: RefOp,
    pub ref_name: String,
    pub old: Option<CommitOid>,
    pub new: CommitOid,
    pub outcome: RefOutcome,
    pub publish: Option<u64>,
    pub confirmed: Option<Action>,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefOp {
    UpdateRef,
    Push,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefOutcome {
    Applied,
    HeadMoved,
    Pushed,
    Refused,
    Unknown,
}

/// What [`Store::gc_trash`] did: entries removed, entries younger than the
/// age floor, entries a row or caller path still names, entries it could
/// not remove completely.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashReport {
    pub removed: u64,
    pub young: u64,
    pub refused: Vec<PathBuf>,
    pub stuck: Vec<PathBuf>,
}

/// `Store::gc_preview`: what the global `gc` would reclaim now (store.md
/// §5.11b). Nothing is written to produce it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPreview {
    pub keep_secs: u64,
    pub floor_secs: u64,
    /// Removed sessions past keep that no running/unknown publish names and
    /// no unreleased snapshot pins.
    pub sessions: Vec<String>,
    /// Released snapshot records past keep, or of a session in `sessions`.
    #[serde(default)]
    pub snapshots: u64,
    /// Publish plans that expired before the retention window.
    #[serde(default)]
    pub plans: u64,
    pub proposals: u64,
    pub attempts: u64,
    pub gc_runs: u64,
    /// Blob rows only reclaimable sessions reference, file missing or past
    /// the age floor.
    pub blobs: u64,
    pub blob_bytes: u64,
    pub trash_eligible: u64,
    pub trash_young: u64,
    pub trash_refused: Vec<PathBuf>,
    /// Entries already queued in `store/trash-purge/` (gc staged them; the
    /// purger is deleting). Not part of `trash_eligible`.
    #[serde(default)]
    pub trash_purge_queued: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<RepoName>,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub started: SystemTime,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub ended: SystemTime,
    pub keep_secs: u64,
    pub sessions: u64,
    pub checkpoints: u64,
    pub overlay_entries: u64,
    /// Released snapshot records. An unreleased one is never collected.
    #[serde(default)]
    pub snapshots: u64,
    /// Publish plans that expired before the retention window.
    #[serde(default)]
    pub plans: u64,
    pub proposals: u64,
    pub attempts: u64,
    pub base_gens: u64,
    pub base_trees: u64,
    pub deps_sets: u64,
    pub blobs: u64,
    pub blob_bytes: u64,
    pub dirs_retired: u64,
    pub trash_removed: u64,
    /// Trash entries moved to the purge queue (not yet deleted) by a gc that
    /// leaves the deleting to the caller's purger.
    #[serde(default)]
    pub trash_staged: u64,
    pub tmp_removed: u64,
    pub stuck: Vec<PathBuf>,
    pub verified: u64,
    pub corrupt: Vec<BlobId>,
    /// Old trash entries the global `gc` left because a row or a git link
    /// still names them (store.md §5.11 step 5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trash_refused: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<StrataError>,
}

/// What [`Store::trash_stage`] did: entries moved into the purge queue,
/// entries younger than the age floor, entries a row or caller path names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageReport {
    pub staged: u64,
    pub young: u64,
    pub refused: Vec<PathBuf>,
}

/// What one [`Store::purge_step`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeStep {
    /// Queue entries now completely gone.
    pub entries_removed: u64,
    /// Filesystem entries removed (files, links, directories).
    pub files_removed: u64,
    /// Queue entries left, not counting stuck ones.
    pub remaining: u64,
    /// The step stopped at its budget or on request; more is queued.
    pub halted: bool,
    /// Queue entries that could not be removed completely.
    pub stuck: Vec<PathBuf>,
}

/// The purger's state for `daemon_status` (store.md §5.11c).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeProgress {
    /// Entries queued in `store/trash-purge/` (stuck ones excluded).
    pub pending_entries: u64,
    pub running: bool,
    /// Since this handle opened.
    pub entries_removed: u64,
    pub files_removed: u64,
    pub stuck: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}
