//! The manifest of a snapshot (types.md, "Snapshots"): every repo of one
//! session, each by workspace generation, commit, base generation and, when
//! tracked, one explicit checkpoint.
//!
//! It holds facts only. A tree never names a commit, so `head` stands beside
//! `base.tree`; content the manifest cannot give back is in `uncaptured`.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::{
    BaseGen, CheckpointId, CommitOid, DepsSet, DepsSetId, RepoName, RepoPath, SessionId, SnapshotId,
};

/// How many paths one [`Uncaptured`] lists. Its `count` is always the total.
pub const UNCAPTURED_PATHS_MAX: usize = 100;

/// One verified version of a session's repos.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub session: SessionId,
    /// The request refused to leave anything out ([`Snapshot::is_complete`]).
    pub strict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(with = "crate::serde_rfc3339")]
    pub created: SystemTime,
    #[serde(with = "crate::serde_rfc3339")]
    pub expires: SystemTime,
    pub capture: SnapshotCapture,
    pub repos: BTreeMap<RepoName, SnapshotRepo>,
}

impl Snapshot {
    /// No workspace held content this manifest leaves out. Only then may a
    /// result for the snapshot count for what the workspaces held.
    pub fn is_complete(&self) -> bool {
        self.repos.values().all(|r| r.uncaptured.is_empty())
    }
}

/// The window the repos were read in. They were scanned one after another
/// and then all scanned again, and no write to a captured file had begun in
/// between: two reads that agree, not one atomic instant of the volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCapture {
    #[serde(with = "crate::serde_rfc3339")]
    pub started: SystemTime,
    #[serde(with = "crate::serde_rfc3339")]
    pub verified: SystemTime,
    /// Captures it took, the verified one included.
    pub attempts: u32,
}

/// One repo of a [`Snapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRepo {
    /// `false`: an untracked sibling, recorded at its fixed base only.
    pub tracked: bool,
    /// The workspace generation. A move raises it.
    pub generation: u64,
    pub head: CommitOid,
    pub base: BaseGen,
    /// The overlay on `base`. Present exactly for a tracked repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointId>,
    /// What the workspace held and `base` plus `checkpoint` do not.
    #[serde(default)]
    pub uncaptured: Vec<Uncaptured>,
    pub deps: SnapshotDeps,
}

/// Workspace content a snapshot does not hold, by kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uncaptured {
    pub kind: UncapturedKind,
    /// The first [`UNCAPTURED_PATHS_MAX`] paths, in byte order.
    pub paths: Vec<RepoPath>,
    pub count: u64,
}

impl Uncaptured {
    /// `None` when there is no path: nothing of this kind was left out.
    pub fn of(kind: UncapturedKind, paths: impl IntoIterator<Item = RepoPath>) -> Option<Self> {
        let all: std::collections::BTreeSet<RepoPath> = paths.into_iter().collect();
        let count = all.len() as u64;
        (count > 0).then(|| Self {
            kind,
            paths: all.into_iter().take(UNCAPTURED_PATHS_MAX).collect(),
            count,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncapturedKind {
    /// Local changes in an untracked sibling: strata records no checkpoint
    /// there, so the snapshot has only its base.
    UntrackedChanges,
    /// Directories holding their own `.git`.
    EmbeddedRepos,
    /// Sockets, FIFOs and devices.
    SpecialFiles,
    /// Files whose setuid, setgid or sticky bits the recorded mode drops.
    ModeBits,
    /// Files at a path of `seed_files` that git neither tracks nor ignores.
    /// strata copies only ignored ones, so something else made them.
    SeedFiles,
    /// Files a fork started with, that it changed and that no scan lists any
    /// more: an ignore rule or a repository of its own covers them, or the
    /// index lost them. Only a merge and a comparison can tell.
    Hidden,
}

/// A repo's dependencies: what its base was sealed with beside what the
/// workspace and this machine had during the capture. The deps dirs
/// themselves are never read, so a snapshot means the sealed set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDeps {
    pub sealed: DepsFacts,
    pub found: DepsFacts,
}

impl SnapshotDeps {
    /// How `found` differs from `sealed`; empty when nothing drifted.
    pub fn drift(&self) -> Vec<DepsDrift> {
        let (sealed, found) = (&self.sealed, &self.found);
        let facts = [
            (found.inputs_hash != sealed.inputs_hash).then_some(DepsDrift::Inputs),
            (found.platform != sealed.platform).then_some(DepsDrift::Platform),
            match &found.toolchain {
                None => Some(DepsDrift::ToolchainUnknown),
                Some(_) if found.toolchain != sealed.toolchain => Some(DepsDrift::Toolchain),
                Some(_) => None,
            },
        ];
        let drift: Vec<DepsDrift> = facts.into_iter().flatten().collect();
        if drift.is_empty() && found.set != sealed.set {
            return vec![DepsDrift::Config];
        }
        drift
    }
}

/// What keys a deps set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepsFacts {
    /// The set these facts key. For `found` it is the one a fresh seal would
    /// use, whether or not it exists. `None`: the toolchain is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<DepsSetId>,
    pub inputs_hash: String,
    pub platform: String,
    /// `None`: `<install program> --version` gave no answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<String>,
}

impl From<&DepsSet> for DepsFacts {
    fn from(set: &DepsSet) -> Self {
        Self {
            set: Some(set.id.clone()),
            inputs_hash: set.inputs_hash.clone(),
            platform: set.platform.clone(),
            toolchain: Some(set.toolchain.clone()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepsDrift {
    /// The install inputs are not the ones the set was sealed from.
    Inputs,
    Platform,
    Toolchain,
    /// The toolchain gave no version, so nothing shows that it still matches.
    ToolchainUnknown,
    /// Inputs, platform and toolchain match, but the repo's deps settings
    /// (`deps_dirs`, nested `seed_caches`, `install`) now key another set.
    Config,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CheckpointReason;

    fn set(c: char) -> DepsSetId {
        DepsSetId::try_from(c.to_string().repeat(64)).unwrap()
    }

    fn facts(id: char, inputs: &str, platform: &str, toolchain: Option<&str>) -> DepsFacts {
        DepsFacts {
            set: toolchain.map(|_| set(id)),
            inputs_hash: inputs.into(),
            platform: platform.into(),
            toolchain: toolchain.map(str::to_owned),
        }
    }

    fn drift(found: DepsFacts) -> Vec<DepsDrift> {
        SnapshotDeps {
            sealed: facts('a', "i", "p", Some("bun 1")),
            found,
        }
        .drift()
    }

    #[test]
    fn drift_names_every_fact_that_differs() {
        assert_eq!(drift(facts('a', "i", "p", Some("bun 1"))), []);
        assert_eq!(
            drift(facts('b', "j", "p", Some("bun 1"))),
            [DepsDrift::Inputs]
        );
        assert_eq!(
            drift(facts('b', "j", "q", Some("bun 2"))),
            [DepsDrift::Inputs, DepsDrift::Platform, DepsDrift::Toolchain]
        );
        assert_eq!(
            drift(facts('a', "i", "p", None)),
            [DepsDrift::ToolchainUnknown],
            "an unread toolchain is drift, never a match"
        );
        assert_eq!(
            drift(facts('b', "i", "p", Some("bun 1"))),
            [DepsDrift::Config],
            "the same facts under other deps settings key another set"
        );
    }

    #[test]
    fn a_checkpoint_of_a_snapshot_is_told_from_every_other_manual_one() {
        let id = SnapshotId::try_from("snap-k3q7xm2a".to_owned()).unwrap();
        assert_eq!(CheckpointReason::snapshot(&id).snapshot_id(), Some(id));
        for message in [
            "snap-k3q7xm2a",
            "snapshot",
            "snapshot tests",
            "snapshot snap-k3q7xm2a and more",
        ] {
            let reason = CheckpointReason::Manual {
                message: message.into(),
            };
            assert_eq!(reason.snapshot_id(), None, "{message:?}");
        }
        assert_eq!(CheckpointReason::BeforePublish.snapshot_id(), None);
    }

    #[test]
    fn a_checkpoint_of_a_merge_is_told_from_every_other_manual_one() {
        let fork = SessionId::try_from("s-k3q7xm2a".to_owned()).unwrap();
        let merge = CheckpointReason::merge(&fork);
        assert_eq!(merge.merged_fork(), Some(fork));
        assert_eq!(merge.snapshot_id(), None);
        for message in [
            "s-k3q7xm2a",
            "merge of",
            "merge of the parser",
            "merge of s-k3q7xm2a and more",
        ] {
            let reason = CheckpointReason::Manual {
                message: message.into(),
            };
            assert_eq!(reason.merged_fork(), None, "{message:?}");
            assert!(!reason.is_own(), "{message:?}");
        }
        let id = SnapshotId::try_from("snap-k3q7xm2a".to_owned()).unwrap();
        assert!(merge.is_own() && CheckpointReason::snapshot(&id).is_own());
        assert!(!CheckpointReason::BeforePublish.is_own());
    }

    #[test]
    fn uncaptured_caps_the_paths_and_keeps_the_count() {
        let path = |i: usize| RepoPath::try_from(format!("f{i:04}")).unwrap();
        assert_eq!(Uncaptured::of(UncapturedKind::SpecialFiles, []), None);
        let many = Uncaptured::of(
            UncapturedKind::UntrackedChanges,
            (0..UNCAPTURED_PATHS_MAX + 7).rev().map(path),
        )
        .unwrap();
        assert_eq!(many.count, UNCAPTURED_PATHS_MAX as u64 + 7);
        assert_eq!(many.paths.len(), UNCAPTURED_PATHS_MAX);
        assert_eq!(many.paths[0], path(0), "byte order, whatever came first");
        let twice = Uncaptured::of(UncapturedKind::ModeBits, [path(1), path(1)]).unwrap();
        assert_eq!((twice.count, twice.paths.len()), (1, 1));
    }

    #[test]
    fn a_manifest_round_trips_and_tolerates_new_fields() {
        let raw = serde_json::json!({
            "id": "snap-abcdefgh", "session": "s-abcdefgh", "strict": false,
            "created": "2026-12-21T10:00:00Z", "expires": "2026-12-28T10:00:00Z",
            "capture": { "started": "2026-12-21T10:00:01Z", "verified": "2026-12-21T10:00:02Z", "attempts": 2 },
            "repos": { "tool": {
                "tracked": false, "generation": 1, "head": "1".repeat(40),
                "base": { "repo": "tool", "tree": "2".repeat(40), "deps": "a".repeat(64) },
                "uncaptured": [{ "kind": "untracked_changes", "paths": ["src/a.ts"], "count": 1 }],
                "deps": {
                    "sealed": { "set": "a".repeat(64), "inputs_hash": "i", "platform": "p", "toolchain": "" },
                    "found": { "set": "a".repeat(64), "inputs_hash": "i", "platform": "p", "toolchain": "" }
                }
            } }
        });
        let snapshot: Snapshot = serde_json::from_value(raw.clone()).unwrap();
        assert!(!snapshot.is_complete());
        assert_eq!(serde_json::to_value(&snapshot).unwrap(), raw);

        let mut newer = raw;
        newer["repos"]["tool"]["deps"]["found"]["added_later"] = serde_json::json!(1);
        newer["added_later"] = serde_json::json!({});
        assert_eq!(serde_json::from_value::<Snapshot>(newer).unwrap(), snapshot);
    }
}
