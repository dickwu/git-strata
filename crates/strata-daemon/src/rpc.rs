//! The json-lines envelope (daemon.md §4, D7).
//!
//! One request per line: `id`, `method`, `params` and an optional `client`; one reply per line:
//! `{"id", "ok": true, "data"}` or `{"id", "ok": false, "error"}`. `id` is a
//! string or a number and is echoed back unchanged. There is no handshake,
//! no token, no scope and no binary framing: the channel is a same-user unix
//! socket (mode 0600) and authority comes from `strata-confirm` per action,
//! never from the connection.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use strata_store::ReasonKind;
use strata_types::{
    CheckpointId, CheckpointReason, Code, CommitOid, MarkState, PlanId, ProposalId, ReleaseGroup,
    RepoName, RepoPath, RunId, SessionId, SnapshotId, StrataError,
};

use crate::{ChainChoice, MAX_FRAME, RpcReject};

macro_rules! methods {
    ($($variant:ident = $name:literal, ro = $ro:literal;)*) => {
        /// The methods in daemon.md §4.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Method { $($variant),* }

        impl Method {
            pub const ALL: &'static [Method] = &[$(Method::$variant),*];

            /// The wire name.
            pub fn name(self) -> &'static str {
                match self { $(Method::$variant => $name),* }
            }

            pub fn from_name(s: &str) -> Option<Method> {
                match s { $($name => Some(Method::$variant),)* _ => None }
            }

            /// I5: read-only methods never queue and never take a write lock.
            pub fn is_read_only(self) -> bool {
                match self { $(Method::$variant => $ro),* }
            }
        }
    };
}

methods! {
    New = "new", ro = false;
    Add = "add", ro = false;
    Status = "status", ro = true;
    Sync = "sync", ro = false;
    Checkpoint = "checkpoint", ro = false;
    Mark = "mark", ro = false;
    Restore = "restore", ro = false;
    Grep = "grep", ro = true;
    Files = "files", ro = true;
    Diff = "diff", ro = true;
    DepsPropose = "deps_propose", ro = false;
    DepsApprove = "deps_approve", ro = false;
    DepsList = "deps_list", ro = true;
    Publish = "publish", ro = false;
    PublishPlan = "publish_plan", ro = true;
    Push = "push", ro = false;
    Assign = "assign", ro = false;
    Rm = "rm", ro = false;
    Gc = "gc", ro = false;
    ResolveMove = "resolve_move", ro = false;
    ChainResolve = "chain_resolve", ro = false;
    ConfigRelax = "config_relax", ro = false;
    ConfigReload = "config_reload", ro = false;
    DaemonStatus = "daemon_status", ro = true;
    Du = "du", ro = true;
    PortsEnsure = "ports_ensure", ro = false;
    PortsReassign = "ports_reassign", ro = false;
    Drain = "drain", ro = false;
    WebhookEmit = "webhook_emit", ro = false;
    WebhookTest = "webhook_test", ro = false;
    FlowLock = "flow_lock", ro = false;
    FlowLocks = "flow_locks", ro = true;
    ArchiveStats = "archive_stats", ro = true;
    ArchiveList = "archive_list", ro = true;
    ArchiveShow = "archive_show", ro = true;
    ArchiveRun = "archive_run", ro = false;
    HistoryList = "history_list", ro = true;
    HistoryShow = "history_show", ro = true;
    HistoryDiff = "history_diff", ro = true;
    SnapshotCreate = "snapshot_create", ro = false;
    SnapshotShow = "snapshot_show", ro = true;
    SnapshotList = "snapshot_list", ro = true;
    SnapshotDrop = "snapshot_drop", ro = false;
    PublishPrepare = "publish_prepare", ro = false;
    PublishExecute = "publish_execute", ro = false;
    PublishStatus = "publish_status", ro = true;
    Fork = "fork", ro = false;
    Compare = "compare", ro = false;
    Merge = "merge", ro = false;
    MemoryResolve = "memory_resolve", ro = true;
}

// Methods classified as reads on the wire that can enter write admission.
// Preview may refresh refs, cross-base diff stores blobs, and search publishes indexes.
const MAY_ADMIT: &[Method] = &[
    Method::PublishPlan,
    Method::Diff,
    Method::Grep,
    Method::Files,
];

impl Method {
    pub(crate) fn may_admit(self) -> bool {
        !self.is_read_only() || MAY_ADMIT.contains(&self)
    }

    /// Requests a drain may stop once their client is gone: read-only
    /// searches whose only write is a shared base index that is published
    /// whole or not at all (`daemon.request_stop`).
    pub(crate) fn cancelable(self) -> bool {
        matches!(self, Method::Grep | Method::Files)
    }
}

/// A field that must be present but may be `null` (a missing one is
/// `Failed`, like any other missing field).
fn nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainThen {
    Stop,
    Restart,
    Hold,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum DrainParams {
    Lease {
        on: bool,
        #[serde(default)]
        ttl_s: Option<u32>,
        #[serde(default)]
        lease_id: Option<String>,
    },
    Seal {
        seal: bool,
        lease_id: String,
        then: DrainThen,
    },
    /// The soft phase (`daemon.drain_prepare`): passes yield, writes run.
    Prepare {
        prepare: bool,
        #[serde(default)]
        ttl_s: Option<u32>,
    },
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewParams {
    #[serde(default)]
    pub base: BTreeMap<RepoName, String>,
    #[serde(deserialize_with = "nullable")]
    pub ticket: Option<String>,
    pub repos: Vec<RepoName>,
    /// Only `repos` get a workspace (session.md D51); absent means false.
    #[serde(default)]
    pub only: bool,
    /// Which agent created the session; absent or null means not known.
    /// A plain string on the wire: the handler validates it as an
    /// `AgentName` so a bad name answers `InvalidInput` reason `agent`.
    /// Old daemons reject the field (deny_unknown_fields), so the CLI sends
    /// it only when `daemon_status.features` has `new.agent`.
    #[serde(default)]
    pub agent: Option<String>,
    /// Skip cloning configured rebuildable seed_caches into the new workspaces.
    #[serde(default)]
    pub no_seed_caches: bool,
}

/// `add` (session.md D52): more repos for an existing session.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddParams {
    pub session: SessionId,
    pub repos: Vec<RepoName>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusParams {
    #[serde(deserialize_with = "nullable")]
    pub cwd: Option<std::path::PathBuf>,
    #[serde(deserialize_with = "nullable")]
    pub session: Option<String>,
    pub all: bool,
    /// Compute each repo's publish chain (status-perf D2). Off by default:
    /// the reply then has no `chains` key at all.
    #[serde(default)]
    pub chains: bool,
    /// The store-only summary `ls` / `status --brief` print (status-perf
    /// C): `{sessions:[SessionSummary]}`. Not with `chains`.
    #[serde(default)]
    pub summary: bool,
    /// With `summary`: each session's workspaces from the store.
    #[serde(default)]
    pub workspaces: bool,
}

/// Main-sync: check branches before every mutation. Hook is a cache-only
/// check, with a Tracker flush; it is never an authorization to move.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncParams {
    #[serde(default)]
    pub caller_pids: Vec<i32>,
    #[serde(default)]
    pub allow_cwd: bool,
    #[serde(default)]
    pub allow_cwd_holders: bool,

    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub cwd: Option<std::path::PathBuf>,
    #[serde(default)]
    pub repos: Vec<RepoName>,
    #[serde(default)]
    pub check: bool,
    #[serde(default = "fetch_default")]
    pub fetch: bool,
    #[serde(default)]
    pub resolved: Vec<RepoPath>,
    #[serde(default)]
    pub keep: Vec<RepoPath>,
    #[serde(default)]
    pub target: Option<CommitOid>,
    #[serde(default)]
    pub generation: Option<u64>,
    #[serde(default)]
    pub accept_diverged: bool,
    #[serde(default)]
    pub hook: bool,
}

fn fetch_default() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointParams {
    pub session: SessionId,
    pub repo: RepoName,
    pub reason: CheckpointReason,
    pub paths: Vec<RepoPath>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkParams {
    pub session: SessionId,
    pub state: MarkState,
    pub note: Option<String>,
    /// Detected like `new`; used only to attribute the setter kind.
    pub agent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreParams {
    pub session: SessionId,
    pub repo: RepoName,
    pub checkpoint: CheckpointId,
    #[serde(deserialize_with = "nullable")]
    pub paths: Option<Vec<RepoPath>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepParams {
    pub pattern: String,
    #[serde(deserialize_with = "nullable")]
    pub session: Option<SessionId>,
    pub all: bool,
    pub ignore_case: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesParams {
    pub session: SessionId,
    pub repo: RepoName,
    pub glob: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffParams {
    pub a: SessionId,
    pub b: SessionId,
    pub repo: RepoName,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepsProposeParams {
    #[serde(default)]
    pub caller_pids: Vec<i32>,
    #[serde(default)]
    pub allow_cwd: bool,
    #[serde(default)]
    pub allow_cwd_holders: bool,

    pub session: SessionId,
    pub repo: RepoName,
    pub switch: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepsApproveParams {
    #[serde(default)]
    pub caller_pids: Vec<i32>,
    #[serde(default)]
    pub allow_cwd: bool,
    #[serde(default)]
    pub allow_cwd_holders: bool,

    pub proposal: ProposalId,
    #[serde(deserialize_with = "nullable")]
    pub sessions: Option<Vec<SessionId>>,
}

/// D33: `store` adds the store-wide gc (`Store::gc_with`: removed
/// sessions, proposals, attempts, blobs, tmp, trash, scrub) after the repo
/// gcs; `dry_run` (only with `store`) answers `Store::gc_preview` and
/// writes nothing. Both default to false (the old `{ "repo": .. }` call).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcParams {
    #[serde(deserialize_with = "nullable")]
    pub repo: Option<RepoName>,
    #[serde(default)]
    pub store: bool,
    #[serde(default)]
    pub dry_run: bool,
    /// next-gc (FEATURES `gc.purge`): the trash step skips the 1 h age floor.
    /// The reference checks still apply. Not with `store` (the floor also
    /// guards in-flight blobs there) and not with a repo.
    #[serde(default)]
    pub purge_now: bool,
    /// Feature `gc.guarded`: exclude concurrent publish, push and gc writes
    /// and check for unresolved outcomes before collecting.
    #[serde(default)]
    pub guarded: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoOptParams {
    #[serde(deserialize_with = "nullable")]
    pub repo: Option<RepoName>,
}

/// Review-2 N2: the read-only plan of a `publish` of this group: which
/// repos it would still commit (`repos`) and which already landed
/// (`already_published`). Nothing is written.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishPlanParams {
    pub group: ReleaseGroup,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub message_for: BTreeMap<RepoName, String>,
}

/// Only strict preparation may request checks of the combined candidates.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishPrepareParams {
    pub group: ReleaseGroup,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub message_for: BTreeMap<RepoName, String>,
    #[serde(default)]
    pub validate_group: bool,
    /// An optional locator. Only the worker can verify a completed strict run.
    #[serde(default)]
    pub memory_run: Option<RunId>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishParams {
    pub group: ReleaseGroup,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub message_for: BTreeMap<RepoName, String>,
    /// Review H2: the publish chain top the cli showed for each repo it
    /// asked to confirm (`null`: it showed no local chain). A repo that
    /// needs a confirmation is refused (`NotConfirmed`, reason
    /// `chain_moved`) when its chain top under the lock is not this one;
    /// a repo missing here counts as "showed no chain top".
    #[serde(default)]
    pub shown: BTreeMap<RepoName, Option<CommitOid>>,
    /// Review-3 T1: the pushing, guarded repos the cli planned to commit
    /// (the ones its TTY gate covered). When present, a repo that needs a
    /// confirmation but is not in it is refused (`NotConfirmed`, reason
    /// `plan_changed`) before any confirmation is asked for. Absent: no
    /// such check (callers other than the cli).
    #[serde(default)]
    pub plan: Option<BTreeSet<RepoName>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushParams {
    pub repo: RepoName,
    /// Review H2: the chain top the cli showed (absent or `null`: none).
    #[serde(default, deserialize_with = "nullable")]
    pub shown: Option<CommitOid>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoParams {
    pub repo: RepoName,
}

/// `ports_ensure`: one workspace's dev-port lease.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortsParams {
    pub session: SessionId,
    pub repo: RepoName,
}

/// `ports_reassign`: `checked` is the base the caller checked for
/// listeners (`null` or absent: it saw no lease); the store refuses a lease
/// that has changed since (`Busy lease_changed`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReassignParams {
    pub session: SessionId,
    pub repo: RepoName,
    #[serde(default)]
    pub checked: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignParams {
    pub group: u64,
    pub path: RepoPath,
    pub session: SessionId,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RmParams {
    pub session: SessionId,
    pub discard: bool,
    /// next-gc (FEATURES `gc.purge`): after a `discard` remove, queue the
    /// directories it retired for deletion at once instead of keeping them in
    /// the trash for the age floor. Human-only: the CLI wants a TTY.
    #[serde(default)]
    pub no_trash: bool,
}

/// No credential field of any kind: `deny_unknown_fields` turns one into
/// `Failed`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveMoveParams {
    pub session: SessionId,
    pub repo: RepoName,
    pub abandon: bool,
    pub accept: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainResolveParams {
    pub repo: RepoName,
    pub choice: ChainChoice,
    /// Review H2: for `Restore`, the chain top the cli showed.
    #[serde(default, deserialize_with = "nullable")]
    pub shown: Option<CommitOid>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonStatusParams {
    #[serde(default)]
    pub verify: bool,
    /// Feature `daemon_status.stages`: add `stages`, where recent work
    /// spent its time. Off by default, so a status poll stays small.
    #[serde(default)]
    pub stages: bool,
    /// Feature `daemon_status.webhooks`: add `webhooks`, the configured ones
    /// and how their last deliveries went. Off by default, like `stages`.
    #[serde(default)]
    pub webhooks: bool,
    /// Feature `daemon_status.runs`: add `runs`, what the operations that do
    /// long work go through, line by line. Off by default, like `stages`.
    #[serde(default)]
    pub runs: bool,
}

/// `du` (§5.12): `refresh` re-sizes every unit in the background.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DuParams {
    #[serde(default)]
    pub refresh: bool,
    /// Stop the size scan now (FEATURES `du.cancel`); the reply also
    /// carries `cancel: {cancelled, dropped}`.
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyParams {}
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRelaxParams {
    pub repo: RepoName,
    #[serde(default)]
    pub shown: Option<crate::PinnedFlags>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookEmitParams {
    pub event: String,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub flow: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub step: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub action_required: Option<strata_notify::ActionRequired>,
    #[serde(default)]
    pub verdict: Option<strata_notify::VerdictBrief>,
    #[serde(default)]
    pub diagnostics: Option<strata_types::FlowDiagnostics>,
    #[serde(default)]
    pub handoff_manifest: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub sync: bool,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookTestParams {
    pub name: String,
}

/// `flow_lock` (feature `flow.lock`). The handler checks `op` and which
/// fields it takes, so a bad value is `InvalidInput`, not an RPC `Failed`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowLockParams {
    /// `acquire`, `renew`, `suspend`, `release`, `enqueue` or `dequeue`.
    pub op: String,
    pub name: String,
    pub run_id: String,
    #[serde(default)]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub ttl_s: Option<u32>,
    #[serde(default)]
    pub flow: Option<String>,
    #[serde(default)]
    pub step: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Post-release settle delay in seconds for `enqueue` (feature `flow.queue`).
    #[serde(default)]
    pub settle_secs: Option<u32>,
    /// Since when the run has been waiting, in milliseconds since 1970, for
    /// `enqueue`: waiters are ordered by it. Default: its first `enqueue`.
    #[serde(default)]
    pub queued_at_ms: Option<u64>,
}

/// The typed params of one request.
#[derive(Clone, Debug, PartialEq)]
pub enum Params {
    New(NewParams),
    Add(AddParams),
    Status(StatusParams),
    Sync(SyncParams),
    Checkpoint(CheckpointParams),
    Mark(MarkParams),
    Restore(RestoreParams),
    Grep(GrepParams),
    Files(FilesParams),
    Diff(DiffParams),
    DepsPropose(DepsProposeParams),
    DepsApprove(DepsApproveParams),
    DepsList(RepoOptParams),
    Publish(PublishParams),
    PublishPlan(PublishPlanParams),
    Push(PushParams),
    Assign(AssignParams),
    Rm(RmParams),
    Gc(GcParams),
    ResolveMove(ResolveMoveParams),
    ChainResolve(ChainResolveParams),
    ConfigRelax(ConfigRelaxParams),
    ConfigReload(EmptyParams),
    DaemonStatus(DaemonStatusParams),
    Du(DuParams),
    PortsEnsure(PortsParams),
    PortsReassign(ReassignParams),
    Drain(DrainParams),
    WebhookEmit(Box<WebhookEmitParams>),
    WebhookTest(WebhookTestParams),
    FlowLock(FlowLockParams),
    FlowLocks(EmptyParams),
    ArchiveStats(EmptyParams),
    ArchiveList(ArchiveListParams),
    ArchiveShow(ArchiveShowParams),
    ArchiveRun(ArchiveRunParams),
    HistoryList(HistoryListParams),
    HistoryShow(HistoryShowParams),
    HistoryDiff(HistoryDiffParams),
    SnapshotCreate(SnapshotCreateParams),
    SnapshotShow(SnapshotParams),
    SnapshotList(SnapshotListParams),
    SnapshotDrop(SnapshotParams),
    PublishPrepare(PublishPrepareParams),
    PublishExecute(PlanParams),
    PublishStatus(PlanParams),
    Fork(ForkParams),
    Compare(CompareParams),
    Merge(MergeParams),
    MemoryResolve(MemoryResolveParams),
}

/// `publish_execute` and `publish_status` (feature `publish.strict_plan`): the
/// plan that a `publish_prepare` made. The id only names it. A push that needs
/// a human asks for one here as in `publish`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanParams {
    pub plan: PlanId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveListParams {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub repo: Option<RepoName>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveShowParams {
    pub session: SessionId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRunParams {
    #[serde(default)]
    pub retention_secs: Option<u64>,
    #[serde(default)]
    pub max_sessions: Option<usize>,
    #[serde(default)]
    pub compact: Option<bool>,
}

/// `history_list`: the checkpoints of one session, a page at a time.
/// `cursor` is the `next_cursor` of the page before; it is only good with
/// the session and filters it came with.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryListParams {
    pub session: SessionId,
    #[serde(default)]
    pub repo: Option<RepoName>,
    /// Any of these; empty: every reason.
    #[serde(default)]
    pub reasons: Vec<ReasonKind>,
    /// Only checkpoints that record a change at this path or under it.
    #[serde(default)]
    pub path: Option<RepoPath>,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub cursor: Option<String>,
}

/// `history_show`: one checkpoint and the paths it changed, a page at a time.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryShowParams {
    pub session: SessionId,
    pub checkpoint: CheckpointId,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub cursor: Option<String>,
}

/// `history_diff`: what changed from checkpoint `from` to checkpoint `to`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryDiffParams {
    pub session: SessionId,
    /// `null`: the base `to` was taken on.
    #[serde(deserialize_with = "nullable")]
    pub from: Option<CheckpointId>,
    pub to: CheckpointId,
    /// Files, or directories with everything under them; empty: everywhere.
    #[serde(default)]
    pub paths: Vec<RepoPath>,
    #[serde(default)]
    pub max_files: Option<u64>,
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    #[serde(default)]
    pub max_text_bytes: Option<u64>,
    #[serde(default)]
    pub cursor: Option<String>,
}

/// `snapshot_create` (feature `snapshot`): one verified version of every
/// repo of an active session.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotCreateParams {
    pub session: SessionId,
    /// Refuse a session whose workspaces hold content the snapshot would
    /// leave out, such as local changes in an untracked sibling.
    #[serde(default)]
    pub strict: bool,
    /// Seconds until the snapshot may be given up; absent means
    /// [`crate::SNAPSHOT_KEEP`]. Outside [`crate::SNAPSHOT_TTL_S`]:
    /// `InvalidInput`, reason `ttl`.
    #[serde(default)]
    pub ttl_s: Option<u64>,
    #[serde(default)]
    pub note: Option<String>,
}

/// `snapshot_show` and `snapshot_drop`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParams {
    pub snapshot: SnapshotId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotListParams {
    #[serde(default)]
    pub session: Option<SessionId>,
    /// Also the released ones whose record is still there.
    #[serde(default)]
    pub all: bool,
}

/// `fork` (feature `session.fork`): a new session that starts from what a
/// snapshot has of another one.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkParams {
    pub snapshot: SnapshotId,
    #[serde(default)]
    pub ticket: Option<String>,
    /// As in [`NewParams::agent`].
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub no_seed_caches: bool,
}

/// `compare` (feature `session.compare`): what each fork of a session did
/// since it was made, and how its checks come out.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompareParams {
    /// The session they were forked from. It may be removed by now.
    pub parent: SessionId,
    #[serde(default)]
    pub no_checks: bool,
}

/// `merge` (feature `session.merge`): bring what a fork did back into the
/// session it was made from.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeParams {
    /// The fork.
    pub from: SessionId,
    /// The session it was forked from.
    pub into: SessionId,
    /// Only say what would happen.
    #[serde(default)]
    pub dry_run: bool,
    /// Where the caller stands, and the rest as in [`SyncParams`].
    #[serde(default)]
    pub cwd: Option<std::path::PathBuf>,
    #[serde(default)]
    pub caller_pids: Vec<i32>,
    #[serde(default)]
    pub allow_cwd: bool,
    #[serde(default)]
    pub allow_cwd_holders: bool,
}

/// Discovery is scoped to a live session. A cwd can only narrow admission.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryResolveParams {
    pub session: SessionId,
    #[serde(default)]
    pub cwd: Option<std::path::PathBuf>,
    #[serde(default)]
    pub repo: Option<RepoName>,
}

/// Only these diagnostics can accompany an unavailable repository.
pub const MEMORY_ROW_REASONS: &[&str] = &[
    "memory_identity",
    "memory_changed",
    "memory_root",
    "memory_manifest",
    "memory_schema",
    "memory_locked",
    "memory_io",
    "memory_read_limit",
];

fn typed<T: DeserializeOwned>(v: Value, wrap: fn(T) -> Params) -> Result<Params, String> {
    serde_json::from_value::<T>(v)
        .map(wrap)
        .map_err(|e| e.to_string())
}

impl Params {
    /// Parse `params` for `method`; any missing, unknown or mistyped field
    /// is an error message (→ `Failed`).
    pub fn parse(method: Method, v: Value) -> Result<Params, String> {
        if !v.is_object() {
            return Err("params must be an object".into());
        }
        match method {
            Method::New => typed(v, Params::New),
            Method::Add => typed(v, Params::Add),
            Method::Status => typed(v, Params::Status),
            Method::Sync => typed(v, Params::Sync),
            Method::Checkpoint => typed(v, Params::Checkpoint),
            Method::Mark => typed(v, Params::Mark),
            Method::Restore => typed(v, Params::Restore),
            Method::Grep => typed(v, Params::Grep),
            Method::Files => typed(v, Params::Files),
            Method::Diff => typed(v, Params::Diff),
            Method::DepsPropose => typed(v, Params::DepsPropose),
            Method::DepsApprove => typed(v, Params::DepsApprove),
            Method::DepsList => typed(v, Params::DepsList),
            Method::Publish => typed(v, Params::Publish),
            Method::PublishPlan => typed(v, Params::PublishPlan),
            Method::Push => typed(v, Params::Push),
            Method::Assign => typed(v, Params::Assign),
            Method::Rm => typed(v, Params::Rm),
            Method::Gc => typed(v, Params::Gc),
            Method::ResolveMove => {
                let p: ResolveMoveParams = serde_json::from_value(v).map_err(|e| e.to_string())?;
                if p.abandon == p.accept {
                    return Err("exactly one of abandon and accept must be true".into());
                }
                Ok(Params::ResolveMove(p))
            }
            Method::ChainResolve => typed(v, Params::ChainResolve),
            Method::ConfigReload => typed(v, Params::ConfigReload),
            Method::ConfigRelax => typed(v, Params::ConfigRelax),
            Method::DaemonStatus => typed(v, Params::DaemonStatus),
            Method::Du => typed(v, Params::Du),
            Method::PortsEnsure => typed(v, Params::PortsEnsure),
            Method::PortsReassign => typed(v, Params::PortsReassign),
            Method::WebhookEmit => typed(v, Params::WebhookEmit),
            Method::WebhookTest => typed(v, Params::WebhookTest),
            Method::FlowLock => typed(v, Params::FlowLock),
            Method::FlowLocks => typed(v, Params::FlowLocks),
            Method::ArchiveStats => typed(v, Params::ArchiveStats),
            Method::ArchiveList => typed(v, Params::ArchiveList),
            Method::ArchiveShow => typed(v, Params::ArchiveShow),
            Method::ArchiveRun => typed(v, Params::ArchiveRun),
            Method::HistoryList => typed(v, Params::HistoryList),
            Method::HistoryShow => typed(v, Params::HistoryShow),
            Method::HistoryDiff => typed(v, Params::HistoryDiff),
            Method::SnapshotCreate => typed(v, Params::SnapshotCreate),
            Method::SnapshotShow => typed(v, Params::SnapshotShow),
            Method::SnapshotList => typed(v, Params::SnapshotList),
            Method::SnapshotDrop => typed(v, Params::SnapshotDrop),
            Method::PublishPrepare => typed(v, Params::PublishPrepare),
            Method::PublishExecute => typed(v, Params::PublishExecute),
            Method::PublishStatus => typed(v, Params::PublishStatus),
            Method::Fork => typed(v, Params::Fork),
            Method::Compare => typed(v, Params::Compare),
            Method::Merge => typed(v, Params::Merge),
            // A serde diagnostic can quote a supplied value or field name.
            Method::MemoryResolve => typed(v, Params::MemoryResolve)
                .map_err(|_| "invalid project memory parameters".to_owned()),
            Method::Drain => {
                let p = serde_json::from_value(v).map_err(|e| e.to_string())?;
                if matches!(p, DrainParams::Seal { seal: false, .. }) {
                    return Err("seal must be true".into());
                }
                Ok(Params::Drain(p))
            }
        }
    }
}

/// One parsed request.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// A JSON string or number, echoed back.
    pub id: Value,
    pub method: Method,
    pub params: Params,
}

impl Request {
    pub(crate) fn serve<T>(self, handler: impl FnOnce(Self) -> T) -> T {
        #[cfg(any(test, feature = "test-seams"))]
        let _audit = admission_audit::Serving::enter(self.method);
        handler(self)
    }
}

#[cfg(any(test, feature = "test-seams"))]
pub(crate) mod admission_audit {
    use super::Method;
    use std::cell::Cell;

    thread_local! {
        static METHOD: Cell<Option<Method>> = const { Cell::new(None) };
        static VIOLATION: Cell<Option<Method>> = const { Cell::new(None) };
    }

    pub(super) struct Serving(Option<Method>);

    impl Serving {
        pub(super) fn enter(method: Method) -> Self {
            Self(METHOD.with(|m| m.replace(Some(method))))
        }
    }

    impl Drop for Serving {
        fn drop(&mut self) {
            METHOD.set(self.0);
            // Best-effort handlers can catch panics internally. Carry the
            // violation past every handler catch, up to the outermost request.
            if self.0.is_none()
                && let Some(method) = VIOLATION.take()
                && !std::thread::panicking()
            {
                panic!(
                    "{} entered write admission outside the parked set",
                    method.name()
                );
            }
        }
    }

    pub(crate) fn check() {
        let method = METHOD.get().or_else(|| {
            crate::locks::request_method()
                .as_deref()
                .and_then(Method::from_name)
        });
        if let Some(method) = method.filter(|m| !m.may_admit()) {
            if METHOD.get().is_some() {
                VIOLATION.set(Some(method));
            }
            panic!(
                "{} entered write admission outside the parked set",
                method.name()
            );
        }
    }
}

/// One reply line.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply(pub Value);

impl Reply {
    /// `{id, ok: true, data}`; `data` is `{}` when the method returns nothing.
    pub fn ok(id: &Value, data: Value) -> Reply {
        let data = if data.is_null() { json!({}) } else { data };
        Reply(json!({ "id": id, "ok": true, "data": data }))
    }

    /// `{id, ok: false, error: {code, message, detail?}}`: an upstream error.
    pub fn error(id: &Value, e: &StrataError) -> Reply {
        let mut err = Map::new();
        err.insert(
            "code".into(),
            serde_json::to_value(e.code).unwrap_or(Value::Null),
        );
        err.insert("message".into(), Value::String(e.message.clone()));
        if let Some(d) = &e.detail {
            err.insert("detail".into(), d.clone());
        }
        Reply(json!({ "id": id, "ok": false, "error": Value::Object(err) }))
    }

    /// `{id, ok: false, error: {rpc, message}}`: no `code`.
    pub fn rejected(id: &Value, rpc: RpcReject, message: impl Into<String>) -> Reply {
        let rpc = match rpc {
            RpcReject::UnknownMethod => "UnknownMethod",
            RpcReject::Failed => "Failed",
        };
        Reply(json!({ "id": id, "ok": false, "error": { "rpc": rpc, "message": message.into() } }))
    }

    /// A line over `MAX_FRAME`: `TooLarge`, `id` null (it was never read).
    pub fn too_large(limit: usize) -> Reply {
        Reply::error(
            &Value::Null,
            &StrataError::new(
                Code::TooLarge,
                format!("request line is longer than {limit} bytes"),
            )
            .with_detail(json!({ "limit": limit })),
        )
    }

    /// The line, newline included.
    pub fn to_line(&self) -> Vec<u8> {
        let mut v = serde_json::to_vec(&self.0).expect("reply serializes");
        v.push(b'\n');
        v
    }

    pub fn write_to(&self, w: &mut dyn Write) -> io::Result<()> {
        w.write_all(&self.to_line())?;
        w.flush()
    }
}

// Keep extension fields optional for every released client. The outer parser
// retains its exact unknown-key diagnostic, including the request id.
#[derive(Deserialize)]
struct EnvelopeOptions {
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

/// The envelope `request_id` of a line `parse_request` accepted
/// (feature `envelope.request_id`), or None.
pub(crate) fn envelope_request_id(line: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(line).ok()?;
    v.get("request_id")?.as_str().map(str::to_string)
}

/// Parse one request line. An `Err` is the reply to send instead.
pub fn parse_request(line: &[u8]) -> Result<Request, Reply> {
    parse_with_client(line, |_| {})
}

/// Receipt owns the diagnostic. Reconstructing a parked request is a pure parse.
pub(crate) fn received(line: &[u8], log: &mut dyn Write) -> Result<Request, Reply> {
    parse_with_client(line, |client| {
        let _ = writeln!(log, "git-stratad: RPC client {client}");
    })
}

fn parse_with_client(line: &[u8], observed: impl FnOnce(&str)) -> Result<Request, Reply> {
    let failed = |id: &Value, m: String| Reply::rejected(id, RpcReject::Failed, m);
    let v: Value =
        serde_json::from_slice(line).map_err(|e| failed(&Value::Null, format!("not json: {e}")))?;
    let Value::Object(mut obj) = v else {
        return Err(failed(&Value::Null, "a request is a json object".into()));
    };
    let id = match obj.remove("id") {
        Some(id @ (Value::String(_) | Value::Number(_))) => id,
        Some(_) => {
            return Err(failed(
                &Value::Null,
                "id must be a string or a number".into(),
            ));
        }
        None => return Err(failed(&Value::Null, "missing id".into())),
    };
    let method = match obj.remove("method") {
        Some(Value::String(m)) => m,
        Some(_) => return Err(failed(&id, "method must be a string".into())),
        None => return Err(failed(&id, "missing method".into())),
    };
    let params = obj.remove("params");
    if let Some(k) = obj
        .keys()
        .find(|k| k.as_str() != "client" && k.as_str() != "request_id")
    {
        return Err(failed(&id, format!("unknown envelope field {k:?}")));
    }
    if obj.get("client").is_some_and(Value::is_null) {
        return Err(failed(&id, "client must be a semantic version".into()));
    }
    if obj.get("request_id").is_some_and(|v| !v.is_string()) {
        return Err(failed(&id, "request_id must be a string".into()));
    }
    let options: EnvelopeOptions = serde_json::from_value(Value::Object(obj))
        .map_err(|e| failed(&id, format!("invalid envelope: {e}")))?;
    if let Some(rid) = &options.request_id
        && !crate::request_ids::valid(rid)
    {
        return Err(failed(
            &id,
            "request_id must be 8 to 64 of [A-Za-z0-9_-]".into(),
        ));
    }
    if let Some(client) = options.client {
        let version = strata_types::release_version(&client)
            .ok_or_else(|| failed(&id, "client must be a semantic version".into()))?;
        observed(&client);
        if version < strata_types::release_version(strata_types::MIN_CLIENT).expect("release floor")
        {
            return Err(Reply::error(&id, &StrataError::new(Code::InvalidInput,
                format!("git-strata {client} is too old; use {} or later", strata_types::MIN_CLIENT))
                .with_detail(json!({"reason":"client_too_old","client":client,"min_client":strata_types::MIN_CLIENT}))));
        }
    }
    let Some(method) = Method::from_name(&method) else {
        return Err(Reply::rejected(
            &id,
            RpcReject::UnknownMethod,
            format!("unknown method {method:?}"),
        ));
    };
    let Some(params) = params else {
        return Err(failed(&id, "missing params".into()));
    };
    let params = Params::parse(method, params)
        .map_err(|m| failed(&id, format!("{}: {m}", method.name())))?;
    Ok(Request { id, method, params })
}

/// What one read off the socket produced.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// One line, the newline stripped.
    Line(Vec<u8>),
    /// A line longer than the limit; it was read to its newline and dropped.
    TooLarge,
    /// End of stream (a trailing partial line is dropped).
    Eof,
}

/// Read one frame with the `MAX_FRAME` limit.
pub fn read_frame(r: &mut dyn BufRead) -> io::Result<Frame> {
    read_frame_limited(r, MAX_FRAME)
}

/// Read one newline-terminated frame of at most `limit` bytes.
pub fn read_frame_limited(r: &mut dyn BufRead, limit: usize) -> io::Result<Frame> {
    let mut line = Vec::new();
    let mut over = false;
    loop {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(Frame::Eof);
        }
        let (chunk, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (&buf[..i], Some(i + 1)),
            None => (buf, None),
        };
        if !over {
            if line.len() + chunk.len() > limit {
                over = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let used = done.unwrap_or(buf.len());
        r.consume(used);
        if done.is_some() {
            return Ok(if over {
                Frame::TooLarge
            } else {
                Frame::Line(line)
            });
        }
    }
}

/// Readiness is "the socket accepts a connection" (no ping method, no pid
/// file): what launchd and the CLI both use.
pub fn ready(socket: &Path, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Serve one connection: frame by frame, parse, hand the request to
/// `handle`, write its reply. Envelope errors are answered here. Returns at
/// end of stream or when a reply cannot be written (the peer is gone; the
/// request that produced it is not replayed).
pub fn serve_connection(
    r: &mut dyn BufRead,
    w: &mut dyn Write,
    limit: usize,
    handle: &mut dyn FnMut(Request) -> Reply,
) -> io::Result<()> {
    loop {
        let reply = match read_frame_limited(r, limit)? {
            Frame::Eof => return Ok(()),
            Frame::TooLarge => Reply::too_large(limit),
            Frame::Line(line) => match received(&line, &mut io::stderr()) {
                Ok(req) => req.serve(&mut *handle),
                Err(reply) => reply,
            },
        };
        reply.write_to(w)?;
    }
}
