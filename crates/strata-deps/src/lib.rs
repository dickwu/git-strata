//! git-strata deps (docs/modules/deps.md): install-input keys, sealed deps-set
//! generations, cold installs, drift, proposals and rollout plans.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use strata_gitio::Git;
use strata_store::Store;
use strata_types::{DepsSetId, Paths, RepoConfig, RepoName, RepoPath, StrataError};

mod adopt;
mod attempts;
mod build;
mod changes;
mod drift;
mod ensure;
mod inputs;
mod layout;
mod open_files;
mod proposal;
mod rollout;
mod seal;
mod seams;
mod snapshot;

pub use adopt::adopt;
pub use attempts::attempts;
pub use build::{build, clone_into, facts_of, find_set, key_of};
#[cfg(feature = "test-seams")]
pub use changes::before_changes_worker;
pub use changes::{
    ChangeKind, Changes, Content, PackageChange, Version, changes, changes_between,
    changes_with_guard,
};
pub use drift::{Drift, drift};
pub use ensure::ensure;
pub use inputs::{
    InputRecord, hash_records, input_records, inputs_hash, is_input, is_input_folded,
    nested_seed_caches, platform, set_id, toolchain,
};
pub use open_files::{
    Hold, OpenFile, open_file_details, open_files, open_files_many, process_parent,
};
pub use proposal::{
    ChainState, Proposal, ProposalOrigin, ProposalState, ProposeArgs, PublishChain, get_proposal,
    main_tip, main_tip_of, observe_main, observe_main_locked, open_proposals, propose,
    publish_chain, snapshot_refs,
};
pub use rollout::{
    RolloutPlan, RolloutStep, SkipReason, Target, classify_rollout, ensure_target, plan_rollout,
    plan_switch, record_rollout,
};
#[cfg(feature = "test-seams")]
pub use seams::test_seams;
pub use snapshot::{
    clean_snapshots, remove_snapshot, snapshot_dir, snapshot_inputs, snapshot_tree,
};

pub type Result<T> = std::result::Result<T, StrataError>;

/// The context of one deps operation. The daemon owns every field.
pub struct Ctx<'a> {
    pub store: &'a Store,
    pub paths: &'a Paths,
    pub repo: &'a RepoName,
    /// `repo`'s configuration (config.md `[repo.<name>]`).
    pub cfg: &'a RepoConfig,
    /// `repo`'s git, opened on the main checkout.
    pub git: &'a Git,
    pub env: &'a InstallEnv,
    /// The daemon's per-repo write lock; deps takes it to seal (§5.3), in
    /// `observe_main` (§5.9) and to register in `ensure_target` (§5.10).
    pub locks: &'a dyn RepoWriteLock,
}

/// The daemon's per-repo write lock (design §8).
pub trait RepoWriteLock: Sync {
    /// Run `f` once while holding `repo`'s write lock, releasing it when `f`
    /// returns. The outer `Err` is only `Busy` (the bounded wait expired and
    /// `f` did not run); `Ok` carries `f`'s result.
    fn with_write(&self, repo: &RepoName, f: &mut dyn FnMut() -> Result<()>) -> Result<Result<()>>;
    /// [`RepoWriteLock::with_write`] that waits at most `patience`, or the usual
    /// bound without one, whatever the caller took or wrote before.
    fn with_write_for(
        &self,
        repo: &RepoName,
        _patience: Option<Duration>,
        f: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Result<()>> {
        self.with_write(repo, f)
    }
    /// Cleanup only: delete a session pin after a committed removal or failed
    /// new/add. This never authorizes new work and is exempt from policy fences.
    fn with_cleanup(
        &self,
        repo: &RepoName,
        f: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Result<()>> {
        self.with_write(repo, f)
    }
    /// Check policy fences before committing removal, without taking a lock.
    fn check_fence(&self, _repos: &[RepoName]) -> Result<()> {
        Ok(())
    }
    /// `with_write`, but only if the lock is free right now: `Busy`
    /// otherwise, never waited for (rm-followups §1.6 T2). The default
    /// waits like `with_write` (a lock nothing else contends for).
    fn try_write(&self, repo: &RepoName, f: &mut dyn FnMut() -> Result<()>) -> Result<Result<()>> {
        self.with_write(repo, f)
    }
    /// Record an expired attempt that the caller will retry after a visible
    /// write. The timestamp belongs to that attempt, not the whole retry loop.
    /// `rm`'s unpin no longer reports one: it is lock-free (new-lock §2.7).
    fn record_long_wait(&self, _repo: &RepoName, _attempt_since: std::time::SystemTime) {}
    /// [`RepoWriteLock::try_write`] whose holder shows as `holder` (the
    /// default keeps `try_write`'s label).
    fn try_write_as(
        &self,
        repo: &RepoName,
        _holder: &str,
        f: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Result<()>> {
        self.try_write(repo, f)
    }
    /// Whether the lock manager is shutting down: work that no longer takes
    /// the lock refuses then exactly as a closed lock would (new-lock §2.4a).
    fn is_shut_down(&self) -> bool {
        false
    }
    /// The default branch's refs of `repo` as of the end of the latest
    /// critical section of its write lock (new-lock §2.1). `None` (no
    /// snapshot) counts as not valid.
    fn ref_snapshot(&self, _repo: &RepoName) -> Option<RefSnapshot> {
        None
    }
    /// Wake the waiters of `repo`'s write lock so that they look at their
    /// abort condition again (the old-tree worker's phase 2, §3.4).
    fn wake(&self, _repo: &RepoName) {}
    /// How often a config reload changed `repo`'s configuration in this
    /// process (new-lock §3.3: a judgement made under one value is void
    /// under another).
    fn config_epoch(&self, _repo: &RepoName) -> u64 {
        0
    }
}

/// The default branch's three refs `publish_chain` reads (origin's tracking
/// ref, the publish chain top, the anchor) as the repo write lock's last
/// holder left them (new-lock design §2.1). The lock refreshes it on every
/// release, so it never shows a writer's mid-section state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefSnapshot {
    pub origin: Option<strata_types::CommitOid>,
    pub chain_top: Option<strata_types::CommitOid>,
    pub anchor: Option<strata_types::CommitOid>,
    /// Counts the refreshes of this repo's snapshot.
    pub generation: u64,
    /// False after a failed refresh (or one skipped while unwinding).
    pub valid: bool,
}

/// The environment `install` and `<program> --version` run with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallEnv {
    /// The explicit PATH (launchd has no user PATH).
    pub path: String,
    /// One `install`'s time limit; the build lock wait is bounded by it too.
    pub timeout: Duration,
    /// Set after sanitization. Empty in production; a test fixture puts its
    /// HOME and Git policy here so children never see the runner's.
    pub child_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl InstallEnv {
    /// Default install time limit: 60 minutes.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60 * 60);
}

/// The deps configuration that enters the set id (§4.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepsConfigKey {
    /// `deps_dirs`, byte order.
    pub deps_dirs: Vec<RepoPath>,
    /// `nested_seed_caches(cfg)`, byte order.
    pub nested_seed_caches: Vec<RepoPath>,
    /// `install` split per config.md §2.4; empty without `install`.
    pub install: Vec<String>,
}

/// One adoption or cold install, mirroring a store attempt record (§4.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildAttempt {
    /// The store's attempt number; the staging dir is `.staging/<id>/`.
    pub id: u64,
    pub repo: RepoName,
    /// The deps set this attempt was to seal.
    pub set: DepsSetId,
    pub kind: BuildKind,
    pub state: BuildState,
    /// Absolute path of the staging directory.
    pub staging: PathBuf,
    /// The install process (a process group leader) of a cold install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub started: SystemTime,
    /// Why it failed (detail shapes in §6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<StrataError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildKind {
    Adopt,
    Build,
}

/// `attempts` reports only these; sealed, refused and attempts whose staging
/// is gone are not reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildState {
    /// The build lock is held: building.
    Running,
    /// Still `running` in the store but nobody holds the build lock: the
    /// holder died. Derived on read, never written back.
    Interrupted,
    /// Install failed or timed out, validation failed, sealing failed, or
    /// closed after its holder died. The scene is kept.
    Failed,
}

#[doc(hidden)]
pub use inputs::empty_inputs_hash;

/// A tightened catalog permanently refuses this admitted operation. A new
/// operation may retry on a new snapshot; contention loops must return it.
pub fn pins_tightened(e: &StrataError) -> bool {
    e.code == strata_types::Code::Busy
        && e.detail
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str())
            == Some("pins_tightened")
}
