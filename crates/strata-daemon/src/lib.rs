//! git-stratad: the per-user daemon (daemon.md). One process per user,
//! json-lines RPC over `<config dir>/daemon.sock`, the repo write locks and
//! session queues, the confirm order, pinned flags and the launchd plist.
//!
//! The daemon owns no domain logic: every method calls one lower-layer
//! function (session, overlay, search, deps, publish, confirm).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use strata_types::{RepoName, SessionId, StrataError};

pub mod activity;
mod archive;
mod auto_close;
pub mod catalog;
mod cdhash;
pub mod client;
mod compare;
pub mod confirm_flow;
mod drain;
pub mod du;
pub mod fetch_after;
mod first_gc;
mod flow_locks;
mod fork;
pub mod handlers;
pub mod history;
pub mod launchd_socket;
pub mod locks;
pub mod memory;
mod merge;
mod notify;
mod pass_log;
pub mod plist;
pub mod purge;
pub mod reload;
mod request_ids;
pub mod resolve;
pub mod rpc;
pub mod skill;
pub mod snapshot;
pub mod startup;
mod store_writer;
mod strict_plan;
pub mod sync_move;
pub mod track;
pub mod upstream;
mod usage;
pub mod waiting;
pub mod worker;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

#[cfg(feature = "test-seams")]
pub mod fixture;

/// Test seams for isolated workers. Re-exporting these lets the CLI's
/// end-to-end tests inject a confirmer through the daemon dependency.
#[cfg(feature = "test-seams")]
pub mod seams {
    pub use crate::flow_locks::FlowLockClock;
    pub use crate::notify::seams::{
        RecordedRequest, RecordingTransport, WebhookClock, WebhookSeams,
    };
    pub use strata_confirm::Confirmer;
    pub use strata_confirm::seams::{
        FakeClock, PromptLog, ScriptedAuth, Verdict, bypass_env_names,
    };

    static SCENE_SYNC_FAILS: std::sync::Mutex<Vec<std::path::PathBuf>> =
        std::sync::Mutex::new(Vec::new());

    /// Review P1-13: make every fsync of a push scene record under `root`
    /// fail with EIO (`on`), or stop doing so. Keyed by root so parallel
    /// tests are unaffected.
    pub fn set_scene_sync_fails(root: &std::path::Path, on: bool) {
        let mut v = SCENE_SYNC_FAILS.lock().unwrap_or_else(|p| p.into_inner());
        v.retain(|r| r != root);
        if on {
            v.push(root.to_path_buf());
        }
    }

    pub(crate) fn scene_sync_fails(p: &std::path::Path) -> bool {
        SCENE_SYNC_FAILS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|r| p.starts_with(r))
    }

    type Hook = std::sync::Arc<dyn Fn() + Send + Sync>;
    static AFTER_CONFIRM: std::sync::Mutex<Vec<(std::path::PathBuf, Hook)>> =
        std::sync::Mutex::new(Vec::new());

    /// Review P1-15: run `hook` after every passed push confirmation of the
    /// daemon whose root is `root`, before its repo lock is taken (`None`
    /// removes it). Keyed by root so parallel tests are unaffected.
    /// `rm --discard` runs it too, before its queue place (new-lock §3.4).
    pub fn set_after_confirm(root: &std::path::Path, hook: Option<Hook>) {
        let mut v = AFTER_CONFIRM.lock().unwrap_or_else(|p| p.into_inner());
        v.retain(|(r, _)| r != root);
        if let Some(h) = hook {
            v.push((root.to_path_buf(), h));
        }
    }

    pub(crate) fn after_confirm(root: &std::path::Path) {
        let h = AFTER_CONFIRM
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|(r, _)| r == root)
            .map(|(_, h)| h.clone());
        if let Some(h) = h {
            h();
        }
    }

    /// `audit.after_rotate`: parks a sidecar's append between its rename and
    /// its open (p1-autoclose §10 row 4).
    pub use crate::audit::{AfterRotate, set_after_rotate as set_audit_after_rotate};
}

/// Test seam point after a passed push confirmation (no-op in a normal
/// build); see `seams::set_after_confirm`.
pub(crate) fn after_confirm(_root: &Path) {
    #[cfg(feature = "test-seams")]
    seams::after_confirm(_root);
}

pub type Result<T> = std::result::Result<T, StrataError>;

/// D2: how long the first lock or queue take of a request waits before
/// anything visible was written (→ `Busy`).
pub const LOCK_WAIT: Duration = Duration::from_secs(30);
/// D7: the longest request line (bytes, excluding the newline).
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Upper bound for a project memory read, across all selected repositories.
pub const MEMORY_READ_BUDGET: Duration = Duration::from_secs(10);
/// D11: how often the reconcile loop runs.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(3600);
/// rm-followups §1.6 T2: how often the catch-up pass runs.
pub const CATCH_UP_EVERY: Duration = Duration::from_secs(60);
/// How long after its last request a session counts as in use. The catch-up
/// pass leaves the others where they are.
pub const IN_USE_FOR: Duration = Duration::from_secs(30 * 60);
/// How often the reconcile thread refreshes seed copies whose main-checkout
/// source changed (`Sessions::refresh_seeds`; a few lstats per seed).
pub const SEED_REFRESH_EVERY: Duration = Duration::from_secs(2);
/// D12: `gc_repo` keep window.
pub const GC_KEEP: Duration = Duration::from_secs(14 * 24 * 3600);
/// D33: the store-wide gc's keep (removed sessions, decided proposals,
/// closed attempts). Longer than [`GC_KEEP`]: what it deletes (checkpoints
/// of removed sessions) cannot be rebuilt. Only `git-strata gc --store`
/// runs it.
pub const STORE_GC_KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long a snapshot protects when `snapshot_create` does not say.
pub const SNAPSHOT_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// What `snapshot_create` takes as `ttl_s`: one minute to 90 days.
pub const SNAPSHOT_TTL_S: std::ops::RangeInclusive<u64> = 60..=90 * 24 * 3600;
/// How long a strict publish plan can be executed.
pub const PLAN_KEEP: Duration = Duration::from_secs(24 * 3600);
/// D1: the system part of the PATH installs and checks run with (launchd
/// gives a bare PATH). [`install_path_for_home`] puts `~/.bun/bin` in front.
pub const DEFAULT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";

/// D1: the PATH installs and checks run with, and the agent's PATH:
/// `<home>/.bun/bin` (bun's own installer puts it there, not in Homebrew),
/// then [`DEFAULT_PATH`].
pub fn install_path_for_home(home: &Path) -> String {
    format!("{}:{DEFAULT_PATH}", home.join(".bun/bin").display())
}

/// Optional request features this daemon serves, listed in
/// `daemon_status.features` so a newer CLI can tell what an older daemon
/// would reject. Additive only. `new.agent`: `new` takes `agent`.
/// `daemon_status.activity` names a reply capability instead: the
/// `daemon_status` fields of the status-bar work (`activity`, `busy`,
/// `volume`, `scan`, `version`, `pid`, `started`);
/// `daemon_status.volume_name`: `volume` also says which volume it measured
/// (`path`, `mount`, `name`).
/// `daemon_status.progress`: a `progress` array of rows for long background
/// work (`{id, source, kind, done?, total?, unit, elapsed_ms, cancel}`).
/// `du.cancel`: `du` takes `cancel` (stop the size scan, keep the figures).
/// `daemon.cdhash_running`: `daemon_status.cdhash` is the running image's
/// CDHash (Security.framework, then the kernel), never the pathname's.
/// `du.measured_private`: the size scan's partial total `measured_bytes`
/// (`daemon_status.scan`, `du.scan`, the `du_scan` progress row) is the
/// private size. 0.3.8 sent the allocated size under that name.
/// `daemon.request_stop`: `daemon_status.inflight[]` and `request` blockers
/// carry `orphaned` (the client of a `grep`/`files` request closed its
/// connection) and `stopping` (a drain or shutdown told that orphaned request
/// to stop); both are omitted when false. Such a request answers `Busy`,
/// reason `cancelled`.
/// `webhook.emit`: `webhook_emit`, `webhook_test` and `[webhooks]` configuration.
/// `flow.lock`: `flow_lock` and `flow_locks`, the named locks of flow runs.
/// `flow.queue`: FIFO waiter queue on `flow_lock` (`enqueue` with
/// `settle_secs` and `queued_at_ms`, `dequeue`) and `flow_locks.queues`.
/// `store.archive`: background cold-session archiving and on-demand lazy archive
/// shard queries (`archive_stats`, `archive_list`, `archive_show`, `archive_run`).
/// `daemon_status.store_writer`: which write has the store to itself, since
/// when, and how many wait for it.
/// `du.trash_on_request`: `du` measures trash only when asked to `refresh`.
/// Every figure has `unmeasured`, the trash entries it leaves out.
/// `session.history`: `history_list`, `history_show` and `history_diff`, the
/// read-only checkpoint history of an open, closed or archived session.
/// `daemon_status.stages`: `daemon_status` takes `stages` and then says where
/// recent work spent its time (`stages.rs`).
/// `snapshot`: multi-repo snapshots (`snapshot_create`, `snapshot_show`,
/// `snapshot_list`, `snapshot_drop`), and `snapshots` in the gc reports.
/// `publish.strict_plan`: `publish_prepare`, `publish_execute` and
/// `publish_status`.
/// `daemon_status.catch_up`: which checkouts are left behind main because
/// nobody uses their session.
/// `daemon_status.webhooks`: `daemon_status` takes `webhooks` and then lists
/// the configured ones, without their secrets, with their last deliveries.
/// `daemon_status.runs`: `daemon_status` takes `runs` and then reports what
/// the operations that do long work go through (`runs.rs`).
/// `gc.guarded`: gc writes can require known outcomes and exclusive
/// admission against publish, push and other gc writes.
/// `publish.validate_group`: `publish_prepare` accepts `validate_group`.
/// `memory.read.v1`: `memory_resolve` verifies the active session's editions.
/// `memory.strict.v1`: `publish_prepare` accepts an optional `memory_run`.
/// `webhook.flow_diagnostics`: `webhook_emit` accepts a stopped flow's diagnostics.
pub const FEATURES: &[&str] = &[
    "new.agent",
    "session.mark",
    "publish.auto_close",
    "session.ports",
    "status.upstream",
    "sync",
    "client.timeout",
    "old_tree.yield",
    "sync.cwd_guard",
    "deps.cwd_guard",
    "publish.message",
    "new.base",
    "rebase.quiet_scope",
    "config.reload",
    "daemon_status.activity",
    "daemon_status.volume_name",
    "daemon.drain",
    "new.fetch_skip",
    "envelope.client",
    "daemon.handover",
    "daemon.seal_check",
    "du.checkouts",
    "daemon.socket_activation",
    "daemon.hold_exit",
    "daemon.drain_prepare",
    "envelope.request_id",
    "gc.purge",
    "daemon.cdhash",
    "daemon_status.progress",
    "du.cancel",
    "daemon.cdhash_running",
    "du.measured_private",
    "daemon.request_stop",
    "webhook.emit",
    "flow.lock",
    "new.no_seed_caches",
    "flow.queue",
    "store.archive",
    "daemon_status.store_writer",
    "du.trash_on_request",
    "session.history",
    "daemon_status.stages",
    "snapshot",
    "publish.strict_plan",
    "session.fork",
    "session.compare",
    "session.merge",
    "daemon_status.catch_up",
    "daemon_status.webhooks",
    "daemon_status.runs",
    "gc.guarded",
    "publish.validate_group",
    "memory.read.v1",
    "memory.strict.v1",
    "webhook.flow_diagnostics",
];

/// The launchd label of the agent.
pub const AGENT_LABEL: &str = "com.gwd.git-stratad";

/// `~/Library/Application Support/git-strata` for `home`.
pub fn config_dir_for_home(home: &Path) -> PathBuf {
    home.join("Library/Application Support/git-strata")
}

/// `<config dir>/daemon.sock`: a same-machine unix socket, nothing else.
pub fn socket_path(config_dir: &Path) -> PathBuf {
    config_dir.join("daemon.sock")
}

/// `<config dir>/daemon.lock`: the single-instance flock.
pub fn lock_path(config_dir: &Path) -> PathBuf {
    config_dir.join("daemon.lock")
}

/// `<config dir>/pins.json`.
pub fn pins_path(config_dir: &Path) -> PathBuf {
    config_dir.join("pins.json")
}

/// `<config dir>/daemon.err.log`.
pub fn err_log_path(config_dir: &Path) -> PathBuf {
    config_dir.join("daemon.err.log")
}

/// The RPC-level refusals (no `code`; daemon.md §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcReject {
    UnknownMethod,
    Failed,
}

/// The pinned safety flags of one repo (pins.json).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedFlags {
    /// None only while reading an entry written before main-sync. Always written.
    #[serde(default)]
    pub sync_deps: Option<strata_types::SyncDeps>,
    pub deploy_on_push: bool,
    pub confirm: bool,
    pub push: bool,
    /// `rm.regenerable` (rm-followups §1.8). A three-field pins.json reads
    /// as empty; an empty list is not written, so such a file stays
    /// readable by an older daemon until a list is pinned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regenerable: Vec<String>,
}

/// What `daemon_status` and the stderr alert report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonWarning {
    AutoRebaseStuck {
        session: SessionId,
        repo: RepoName,
        reason: String,
        attempts: u64,
        rev: u64,
        since: SystemTime,
    },
    Quarantine {
        path: PathBuf,
    },
    AttachOutside {
        reason: String,
        index: PathBuf,
    },
    LongHold {
        repo: RepoName,
        method: String,
        since: SystemTime,
        /// Status-bar §3.1: the holder's origin; absent from an older daemon.
        #[serde(default)]
        origin: Option<locks::Origin>,
        /// The holder's subject (`locks::with_subject`), else its request's
        /// session; absent from an older daemon.
        #[serde(default)]
        session: Option<SessionId>,
    },
    LongWait {
        repo: Option<RepoName>,
        session: Option<SessionId>,
        method: String,
        since: SystemTime,
        attempt_since: SystemTime,
    },
    UnknownPublish {
        id: u64,
    },
    PublishRunning {
        id: u64,
    },
    ConfigRelaxPending {
        repo: RepoName,
    },
    ConfigReloadFailed {
        reason: String,
        detail: serde_json::Value,
        hash: String,
    },
    ConfigRestartRequired {
        fields: Vec<String>,
    },
    CatalogGrowth {
        generations: usize,
    },
    StorePoisoned,
    VerifyFailed {
        message: String,
    },
    AnchorNotAdvanced {
        repo: RepoName,
    },
    FetchFailed {
        repo: RepoName,
    },
    /// Review M6: a standalone (or restore) push whose outcome is unknown;
    /// its staging directory `scene` (with `push.json`) is kept.
    UnknownPush {
        repo: RepoName,
        commit: strata_types::CommitOid,
        scene: PathBuf,
    },
    /// The staging directory `path` of publish `id`, which no longer runs: its
    /// outcome was unknown, or the directory could not be removed. A gitfile in
    /// it leads into the main repository.
    PublishStagingLeft {
        id: u64,
        repo: RepoName,
        path: PathBuf,
    },
    /// Review P1-5: a `refs/strata/**/*.lock` left by a killed ref
    /// transaction, removed at startup.
    StaleRefLock {
        repo: RepoName,
        path: PathBuf,
    },
}

/// One held repo write lock (status / daemon_status).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockHold {
    pub repo: RepoName,
    pub method: String,
    /// The holder's subject (`locks::with_subject`), else its request's session.
    pub session: Option<SessionId>,
    pub since: SystemTime,
    /// Status-bar §3.1: absent from an older daemon.
    #[serde(default)]
    pub origin: Option<locks::Origin>,
    /// Status-bar §3.1: how long it has been held; absent from an older daemon.
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
}

/// `chain_resolve`'s choice; serialized as the variant name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChainChoice {
    AcceptOriginReplay,
    AcceptOriginDrop,
    Restore,
}

mod audit;
pub mod busy;
pub mod main_sync;
pub mod periodic_fetch;
pub mod runs;
pub mod stages;
pub mod volume;
