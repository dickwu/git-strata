use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::{
    AgentName, BlobId, CheckpointId, CommitOid, DepsSetId, ProposalId, RepoId, RepoName, RepoPath,
    SessionId, SnapshotId, TreeOid,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BaseGen {
    pub repo: RepoName,
    pub tree: TreeOid,
    pub deps: DepsSetId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepsSet {
    pub id: DepsSetId,
    pub repo: RepoName,
    pub inputs_hash: String,
    pub platform: String,
    pub toolchain: String,
    pub dirs: Vec<RepoPath>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseManifest {
    pub tree: TreeOid,
    pub entries: BTreeMap<RepoPath, ManifestEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub blob: BlobId,
    pub mode: u32,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayEntry {
    pub path: RepoPath,
    #[serde(flatten)]
    pub kind: EntryKind,
    pub mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum EntryKind {
    Added { blob: BlobId },
    Modified { blob: BlobId },
    Deleted,
    Renamed { from: RepoPath, blob: BlobId },
    Untracked { blob: BlobId },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: CheckpointId,
    pub session: SessionId,
    pub repo: RepoName,
    pub base: BaseGen,
    #[serde(with = "crate::serde_rfc3339")]
    pub at: SystemTime,
    pub reason: CheckpointReason,
    pub entries: Vec<OverlayEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum CheckpointReason {
    ToolCall { id: String },
    Manual { message: String },
    BeforePublish,
    BeforeRestore,
    BeforeRollout,
    BeforeRemove,
}

const SNAPSHOT_MESSAGE: &str = "snapshot ";
const MERGE_MESSAGE: &str = "merge of ";

impl CheckpointReason {
    /// The reason of a checkpoint a snapshot records. It is a manual one, so
    /// the store and every earlier reader take it as it is.
    pub fn snapshot(id: &SnapshotId) -> Self {
        Self::Manual {
            message: format!("{SNAPSHOT_MESSAGE}{id}"),
        }
    }

    /// The snapshot that recorded this checkpoint.
    pub fn snapshot_id(&self) -> Option<SnapshotId> {
        let Self::Manual { message } = self else {
            return None;
        };
        SnapshotId::try_from(message.strip_prefix(SNAPSHOT_MESSAGE)?.to_owned()).ok()
    }

    /// The reason of the first checkpoint after a merge of `fork`. A manual
    /// one, like [`CheckpointReason::snapshot`].
    pub fn merge(fork: &SessionId) -> Self {
        Self::Manual {
            message: format!("{MERGE_MESSAGE}{fork}"),
        }
    }

    /// The fork whose merge recorded this checkpoint.
    pub fn merged_fork(&self) -> Option<SessionId> {
        let Self::Manual { message } = self else {
            return None;
        };
        SessionId::try_from(message.strip_prefix(MERGE_MESSAGE)?.to_owned()).ok()
    }

    /// Whether the message is strata's own. It says nothing about the work, so
    /// no publish may quote it.
    pub fn is_own(&self) -> bool {
        self.snapshot_id().is_some() || self.merged_fork().is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub session: SessionId,
    pub repo: RepoName,
    pub checkpoint: CheckpointId,
    pub paths: Vec<RepoPath>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseGroup {
    pub id: u64,
    pub batches: Vec<Batch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishTarget {
    pub branch: String,
    pub push: bool,
    pub confirm: bool,
    /// `publish.auto_close` for this repo; absent inherits `[publish]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_close: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "message")]
pub enum PushOutcome {
    Pushed,
    Refused(String),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionManifest {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    /// The AI agent that created the session (CLI detection or `--agent`);
    /// absent for sessions from before schema v2 or with no agent detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub root: PathBuf,
    pub repos: BTreeMap<RepoName, WorkspaceState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub base: BaseGen,
    pub head: CommitOid,
    pub path: PathBuf,
    pub tracked: bool,
}

#[derive(Debug)]
pub struct ConfirmToken {
    pub action: Action,
    pub issued: Instant,
    pub nonce: u128,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Action {
    /// `url`: origin's effective push URL, read before the prompt and shown
    /// on it (userinfo redacted, [`display_url`]); the push goes to exactly
    /// it, and a different URL under the repo lock is `NotConfirmed`
    /// (`remote_changed`). Serialized redacted too (store records, error
    /// details never hold a token); empty only in a record written before
    /// review P1-15 (`serde(default)`). [实现时补的决定]
    PushDeploy {
        repo: RepoName,
        branch: String,
        #[serde(default, serialize_with = "ser_display_url")]
        url: String,
    },
    DepsApprove {
        proposal: ProposalId,
    },
    /// `kept_trees`: rm-followups §1.4 G4 item 5, the kept pre-move trees
    /// with a late-write notice the discard also throws away (read before
    /// the prompt and named on it; `rm` binds the token to the same list).
    RemoveDiscard {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept_trees: Vec<KeptTreeRef>,
    },
    ConfigRelax {
        repo: RepoId,
    },
}

/// A kept pre-move tree named on `rm --discard`'s prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptTreeRef {
    pub path: String,
    /// Late-written files in it (0: its activity baseline is unreadable).
    pub count: u64,
}

/// A push URL as shown to a person (prompt, plan, error detail): the
/// userinfo of a `scheme://userinfo@host/...` URL (which may hold a token)
/// becomes `***`; anything else is kept as is. The binding itself always
/// compares the full URL. [实现时补的决定] (review P1-15)
pub fn display_url(url: &str) -> String {
    let Some(i) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[i + 3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{}***{}", &url[..i + 3], &rest[at..]),
        None => url.to_string(),
    }
}

fn ser_display_url<S: serde::Serializer>(url: &str, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&display_url(url))
}
