//! Shared main-sync status wire types (main-sync design §5).
use crate::{CommitOid, DepsSetId, ProposalId, RepoName, RepoPath, SyncDeps, TreeOid};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::SystemTime;

/// A move kept the session's bytes under this pinned rm.regenerable rule.
/// An unrelated later move does not change the original decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedGenerated {
    pub path: RepoPath,
    pub pattern: String,
    pub target: CommitOid,
    #[serde(with = "crate::serde_rfc3339")]
    pub retained_at: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upstream {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of_rm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    pub clean: bool,
    pub repos: BTreeMap<RepoName, RepoUpstream>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoUpstream {
    #[serde(default)]
    pub ahead: u32,
    pub following: bool,
    /// The repo follows main, but this session does not while it has forks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held_by_forks: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u32>,
    pub capped: bool,
    pub unchecked: bool,
    pub diverged: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_only: Vec<CommitOid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<UpstreamMain>,
    pub base_head: CommitOid,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<UpstreamCommit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deps: Option<UpstreamDeps>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<UpstreamAuto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<RepoPath>,
    /// Subset of conflicts with a recorded regeneration decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_generated: Vec<RetainedGenerated>,
    /// Completion time of the move that recorded this workspace generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts_since: Option<String>,
    /// Whether all stored paths match the pinned regenerable policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts_regenerable: Option<bool>,
    /// Hook only. Stored conflicts have no pending row, so their latch lives
    /// here. Auto deferrals use `auto.escalation_new` independently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts_escalation_new: Option<bool>,
    /// Tracked edits on both sides. Counts include paths past the display cap.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_paths: Vec<RepoPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_count: Option<u64>,
    /// Only text paths with conflicting merge regions. No count means the
    /// background worker could not yet confirm or rule out overlaps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap_paths: Vec<RepoPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_count: Option<u64>,
    /// Hook only. Independent of stored conflicts and actual move deferrals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_escalation_new: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpublished: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamMain {
    pub head: CommitOid,
    pub tree: TreeOid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamCommit {
    pub oid: CommitOid,
    pub subject: String,
    pub author: String,
    pub own: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamDeps {
    pub proposal: ProposalId,
    pub mode: SyncDeps,
    pub state: String,
    pub from: DepsSetId,
    pub to: DepsSetId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// `install_failed` only: the worker's error; `detail.staging` is the
    /// kept staging to inspect and remove before `deps approve` (O8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamAuto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_at: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub escalation_new: bool,
    pub source: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub since: String,
    pub attempts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<UpstreamMain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}
