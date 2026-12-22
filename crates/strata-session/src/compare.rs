//! What a fork did since it was made (session.md, "Comparing forks").
//!
//! Both ends come from the store: the checkpoint a fork recorded when it was
//! made, and a snapshot of what it has now. So an answer does not mix two
//! moments. The workspace is looked at for one thing only: whether a file the
//! snapshot does not list is gone, or just hidden from git.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use strata_deps::{Changes, Content, Version};
use strata_overlay::{MergeOptions, MergeState, Overlay, state_changes, state_content};
use strata_store::{ForkRecord, SnapshotRecord};
use strata_types::{BaseGen, CheckpointId, CommitOid, RepoName, RepoPath, SessionId, Uncaptured};

use crate::hidden::add_hidden;
use crate::merge::MergedFile;
use crate::{Result, Sessions};

/// The largest file that dependencies are read from.
const INPUT_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// One repo of a session at one moment.
#[derive(Clone, Debug)]
pub struct RepoState {
    pub tracked: bool,
    pub head: CommitOid,
    pub base: BaseGen,
    /// What it has on top of `base`. Nothing for an untracked repo.
    pub changes: Overlay,
}

/// Every repo of a session at one moment: enough to build its workspaces
/// again.
pub type WorkState = BTreeMap<RepoName, RepoState>;

/// What a fork has now.
#[derive(Clone, Debug)]
pub struct ForkNow {
    pub state: WorkState,
    /// Files it started with that it changed and that no scan lists any more.
    /// `state` has them as they were, and no checkpoint has the change.
    pub hidden: BTreeMap<RepoName, Uncaptured>,
}

/// One path that a fork has differently from its start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkedFile {
    #[serde(flatten)]
    pub file: MergedFile,
    /// Lines added and removed. Both are absent for a file that is not text,
    /// or too large to count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u64>,
}

/// What a fork did in one repo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoWork {
    pub files: Vec<WorkedFile>,
    /// The paths of `files` that dependencies are installed from.
    pub install_inputs: Vec<RepoPath>,
    /// What they mean in packages. `None` without `install_inputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<Changes>,
}

impl Sessions<'_> {
    /// The state a finished fork started from.
    pub fn fork_start(&self, fork: &ForkRecord) -> Result<WorkState> {
        let repos = fork.repos.iter().map(|(repo, at)| {
            let state = RepoState {
                tracked: at.tracked,
                head: at.head.clone(),
                base: at.base.clone(),
                changes: self.changes_at(&fork.session, &at.base, at.checkpoint)?,
            };
            Ok((repo.clone(), state))
        });
        repos.collect()
    }

    /// The state that `snapshot`, just taken of a fork, holds. A file of
    /// `start` that the fork still has is in it as well, listed or not: the
    /// fork did not delete it.
    pub fn fork_now(&self, start: &WorkState, snapshot: &SnapshotRecord) -> Result<ForkNow> {
        let session = self.live_session(&snapshot.request.session)?.manifest;
        let mut out = ForkNow {
            state: BTreeMap::new(),
            hidden: BTreeMap::new(),
        };
        for (repo, at) in snapshot.manifest.iter().flat_map(|m| &m.repos) {
            let mut changes = self.changes_at(&session.id, &at.base, at.checkpoint)?;
            let was = start.get(repo).filter(|_| at.tracked);
            if let Some((was, ws)) = was.zip(session.repos.get(repo)) {
                let base = self.base_of(&at.base)?;
                let (all, changed) = add_hidden(&ws.path, &base, &was.changes, changes)?;
                out.hidden.extend(changed.map(|c| (repo.clone(), c)));
                changes = all;
            }
            let state = RepoState {
                tracked: at.tracked,
                head: at.head.clone(),
                base: at.base.clone(),
                changes,
            };
            out.state.insert(repo.clone(), state);
        }
        Ok(out)
    }

    fn changes_at(
        &self,
        session: &SessionId,
        base: &BaseGen,
        checkpoint: Option<CheckpointId>,
    ) -> Result<Overlay> {
        Ok(match checkpoint {
            Some(id) => Overlay::from_checkpoint(&self.store.checkpoint(session, id)?),
            None => Overlay::empty(base.clone()),
        })
    }

    /// What `now` has differently from `start` in every repo of a fork.
    pub fn work_since(
        &self,
        start: &WorkState,
        now: &WorkState,
    ) -> Result<BTreeMap<RepoName, RepoWork>> {
        let repos = now.iter().filter_map(|(repo, is)| {
            let was = start.get(repo)?;
            let work = self.repo_work(repo, &was.changes, is);
            Some(work.map(|work| (repo.clone(), work)))
        });
        repos.collect()
    }

    fn repo_work(&self, repo: &RepoName, was: &Overlay, is: &RepoState) -> Result<RepoWork> {
        let (cfg, git) = (self.repo_cfg(repo)?, self.git(repo)?);
        let base = self.base_of(&is.base)?;
        // Every worktree of a repository shares its configuration.
        let ignorecase = git.main_ignorecase()?;
        let state = |overlay| MergeState {
            overlay,
            blobs: self.store,
        };
        let (from, to) = (state(was), state(&is.changes));
        let options = MergeOptions::for_base(&base, ignorecase)?;
        let changes = state_changes(&base, from, to, &options)?;
        let files: Vec<WorkedFile> = changes
            .iter()
            .map(|c| WorkedFile {
                file: MergedFile::from(&c.entry),
                added: c.lines.map(|l| l.added as u64),
                removed: c.lines.map(|l| l.removed as u64),
            })
            .collect();
        let install_inputs = MergedFile::install_inputs(cfg, files.iter().map(|f| &f.file));
        let packages = (!install_inputs.is_empty()).then(|| {
            strata_deps::changes_between(&install_inputs, |version, path| {
                let state = match version {
                    Version::Before => from,
                    Version::After => to,
                };
                Ok(match state_content(&base, state, path, INPUT_MAX_BYTES)? {
                    Some(Some(bytes)) => Content::Is(bytes),
                    Some(None) => Content::Absent,
                    None => Content::Unread,
                })
            })
        });
        Ok(RepoWork {
            files,
            install_inputs,
            packages: packages.transpose()?,
        })
    }
}
