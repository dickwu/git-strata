//! Merging a fork back into the session it was made from (session.md,
//! "Merging a fork").
//!
//! All three sides are changes of one base tree: what the fork started from,
//! what the parent has now, and what the fork has now. Only what the fork did
//! since its start comes over. What the parent did meanwhile stays. Where
//! both touched the same thing nothing is written, and the answer names it.
//!
//! The order is what protects. Both sessions are captured, every repo is
//! merged in memory, every new workspace is built beside the one it replaces
//! and compared with the merge, and then both sessions are looked at again.
//! Up to there a failure leaves the parent as it was. Only then are the
//! workspaces swapped, one after the other: no volume swaps several
//! directories at once. What stops in between leaves some repos merged and
//! others not, the store knows which, and the same merge run again does the
//! rest.

mod occupied;
mod sides;
mod staging;
mod write;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_deps::RepoWriteLock;
use strata_overlay::{Merge, MergeConflict};
use strata_types::{
    CheckpointId, Code, EntryKind, OverlayEntry, RepoConfig, RepoName, RepoPath, SessionId,
    SnapshotId, StrataError, Uncaptured,
};

pub use sides::MergeSince;
pub(crate) use sides::left_base;
use sides::{Session, Sides};

use crate::snapshot::SnapshotTrackers;
use crate::{Result, Sessions};

/// How many paths a refusal names per repo.
const PATHS_MAX: usize = 20;

/// What a caller asks for.
#[derive(Clone, Debug)]
pub struct MergeAsk {
    /// The fork whose work is brought over.
    pub from: SessionId,
    /// The session it was forked from.
    pub into: SessionId,
    /// Only say what would happen.
    pub dry_run: bool,
    /// How long the parent stays protected as it was before the merge.
    pub keep: Duration,
}

/// Scan state a caller lends, for both sessions.
#[derive(Default)]
pub struct MergeTrackers<'t> {
    pub parent: SnapshotTrackers<'t>,
    pub fork: SnapshotTrackers<'t>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// One path of the parent's workspace that the merge changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedFile {
    pub path: RepoPath,
    pub change: FileChange,
    /// The old name of a renamed file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<RepoPath>,
}

impl MergedFile {
    /// The paths of `files`, old names included, that the dependencies of
    /// `cfg`'s repo are installed from.
    pub(crate) fn install_inputs<'f>(
        cfg: &RepoConfig,
        files: impl Iterator<Item = &'f MergedFile>,
    ) -> Vec<RepoPath> {
        let named = files.flat_map(|f| [Some(&f.path), f.from.as_ref()]);
        let inputs = named.flatten();
        let inputs = inputs.filter(|p| strata_deps::is_input_folded(cfg, p));
        inputs.cloned().collect()
    }
}

impl From<&OverlayEntry> for MergedFile {
    fn from(e: &OverlayEntry) -> Self {
        let (change, from) = match &e.kind {
            EntryKind::Added { .. } | EntryKind::Untracked { .. } => (FileChange::Added, None),
            EntryKind::Modified { .. } => (FileChange::Modified, None),
            EntryKind::Deleted => (FileChange::Deleted, None),
            EntryKind::Renamed { from, .. } => (FileChange::Renamed, Some(from.clone())),
        };
        Self {
            path: e.path.clone(),
            change,
            from,
        }
    }
}

/// What a merge does to one repo of the parent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMerge {
    /// What the fork's work is measured from, and that state of the fork.
    pub since: MergeSince,
    pub fork_from: CheckpointId,
    /// The fork's checkpoint that was merged. None in a dry run, like the
    /// other checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_to: Option<CheckpointId>,
    /// The parent's checkpoints before and after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<CheckpointId>,
    /// What changes in the parent's workspace. Empty: it stays the one it is.
    pub files: Vec<MergedFile>,
    /// Both sides changed these, and the changes went together.
    pub merged: Vec<RepoPath>,
    /// `.strata/lww` paths both sides changed: the fork's content replaces
    /// the parent's.
    pub lww: Vec<RepoPath>,
    pub conflicts: Vec<MergeConflict>,
    /// The paths of `files` that dependencies are installed from. What is
    /// installed in the workspace is still from before.
    pub install_inputs: Vec<RepoPath>,
    /// Untracked files of the parent that git ignores now, because the merge
    /// changed the ignore rules, and the reverse. The files are untouched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub now_ignored: Vec<RepoPath>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub now_visible: Vec<RepoPath>,
    /// The replaced workspace, while something in it is still needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_tree: Option<PathBuf>,
}

/// What a merge did, or would do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReport {
    pub from: SessionId,
    pub into: SessionId,
    pub dry_run: bool,
    /// Whether every repo merges without a decision. If not, nothing was
    /// written, and `repos.<repo>.conflicts` says what has to be decided.
    pub clean: bool,
    /// The number of the recorded merge, once it was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<u64>,
    /// The parent as it was before. None when no workspace was replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotId>,
    /// Every repo that both sessions track.
    pub repos: BTreeMap<RepoName, RepoMerge>,
    /// What the fork's workspaces hold and no checkpoint does. It is not
    /// merged.
    pub left_out: BTreeMap<RepoName, Vec<Uncaptured>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Value>,
}

impl MergeReport {
    /// Whether another workspace of `repo` is in place now.
    pub fn replaced(&self, repo: &RepoName) -> bool {
        self.merge.is_some() && self.repos.get(repo).is_some_and(|r| !r.files.is_empty())
    }
}

/// `paths` as [`changing`] names them.
fn listed(paths: &[&RepoPath]) -> Value {
    json!({ "count": paths.len(), "paths": &paths[..paths.len().min(PATHS_MAX)] })
}

/// Files of a session were written while they were read.
fn changing(
    session: &SessionId,
    repos: impl IntoIterator<Item = (RepoName, Value)>,
) -> StrataError {
    let repos: BTreeMap<RepoName, Value> = repos.into_iter().collect();
    let names: Vec<&str> = repos.keys().map(|r| r.as_str()).collect();
    let message = format!(
        "{} of session {session} changed during the merge, and nothing was merged there; stop what writes to it and run the merge again",
        names.join(", ")
    );
    StrataError::new(Code::Busy, message).with_detail(json!({
        "reason": "workspace_changing",
        "session": session,
        "repos": repos,
    }))
}

/// A path that changed under a dry run is not a conflict of the merge.
fn read_twice(e: StrataError) -> StrataError {
    let reason = e.detail.as_ref().map(|d| &d["reason"]);
    if reason != Some(&json!(strata_overlay::CHANGED_SINCE_SCAN)) {
        return e;
    }
    StrataError::new(
        Code::Busy,
        format!("a workspace changed while it was read: {}", e.message),
    )
    .with_detail(json!({ "reason": "workspace_changing", "cause": e.detail }))
}

impl Sessions<'_> {
    /// Merge what a fork did into the session it was made from. The caller
    /// holds the queues of both.
    ///
    /// A merge that needs a decision is a report with `clean: false`, and no
    /// error; nothing was written then, with or without `dry_run`. An error
    /// without `detail.merge` left the parent as it was. One with it stopped
    /// between two repos, and names the repos that are merged.
    pub fn merge_fork(&self, ask: &MergeAsk, trackers: MergeTrackers<'_>) -> Result<MergeReport> {
        self.refuse_if_shut_down()?;
        let sides = self.merge_sides(ask)?;
        let repos: Vec<RepoName> = sides.parent.manifest.repos.keys().cloned().collect();
        self.locks.check_fence(&repos)?;
        if !ask.dry_run {
            return self.write_merge(ask, &sides, trackers);
        }
        let parent = self.survey_session(&sides.parent, &sides, trackers.parent)?;
        let fork = self.survey_fork(&sides, trackers.fork)?;
        let plan = self
            .plan_merge(&sides, &parent, &fork)
            .map_err(read_twice)?;
        Ok(report(ask, &sides, &parent, &fork, &plan))
    }
}

/// What is known once every repo is merged in memory.
fn report(
    ask: &MergeAsk,
    sides: &Sides<'_>,
    parent: &Session,
    fork: &Session,
    plan: &BTreeMap<RepoName, Merge>,
) -> MergeReport {
    let repos = plan.iter().map(|(repo, merge)| {
        let side = &sides.repos[repo];
        let files: Vec<MergedFile> = merge.apply.entries.iter().map(MergedFile::from).collect();
        let row = RepoMerge {
            since: side.since,
            fork_from: side.fork_from,
            fork_to: fork.repos[repo].checkpoint,
            before: parent.repos[repo].checkpoint,
            after: None,
            install_inputs: MergedFile::install_inputs(side.cfg, files.iter()),
            files,
            merged: merge.merged.clone(),
            lww: merge.lww.clone(),
            conflicts: merge.conflicts.clone(),
            now_ignored: Vec::new(),
            now_visible: Vec::new(),
            old_tree: None,
        };
        (repo.clone(), row)
    });
    let left_out = fork.left_out.iter().filter(|(_, left)| !left.is_empty());
    MergeReport {
        from: ask.from.clone(),
        into: ask.into.clone(),
        dry_run: ask.dry_run,
        clean: plan.values().all(|m| m.conflicts.is_empty()),
        merge: None,
        snapshot: None,
        repos: repos.collect(),
        left_out: left_out
            .map(|(repo, left)| (repo.clone(), left.clone()))
            .collect(),
        warnings: Vec::new(),
    }
}
