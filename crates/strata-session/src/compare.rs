//! What a fork did since it was made (session.md, "Comparing forks").
//!
//! Both ends come from the store: the checkpoint a fork recorded when it was
//! made, and a snapshot of what it has now. No workspace is read here, so an
//! answer cannot mix two moments.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use strata_deps::{Changes, Content, Version};
use strata_overlay::{MergeOptions, MergeState, Overlay, state_changes, state_content};
use strata_store::{ForkRecord, SnapshotRecord};
use strata_types::{BaseGen, CheckpointId, CommitOid, RepoName, RepoPath, SessionId};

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

    /// The state a snapshot holds.
    pub fn snapshot_state(&self, snapshot: &SnapshotRecord) -> Result<WorkState> {
        let session = &snapshot.request.session;
        let repos = snapshot.manifest.iter().flat_map(|m| &m.repos);
        let repos = repos.map(|(repo, at)| {
            let state = RepoState {
                tracked: at.tracked,
                head: at.head.clone(),
                base: at.base.clone(),
                changes: self.changes_at(session, &at.base, at.checkpoint)?,
            };
            Ok((repo.clone(), state))
        });
        repos.collect()
    }

    fn changes_at(
        &self,
        session: &SessionId,
        base: &BaseGen,
        checkpoint: Option<CheckpointId>,
    ) -> Result<Overlay> {
        match checkpoint {
            Some(id) => Ok(Overlay::from_checkpoint(
                &self.store.checkpoint(session, id)?,
            )),
            None => Ok(Overlay {
                base: base.clone(),
                entries: Vec::new(),
            }),
        }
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
        let ignorecase = git.read_index(&cfg.path)?.ignorecase;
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
                let content = state_content(&base, state, path, INPUT_MAX_BYTES)?;
                Ok(content.map_or(Content::Unread, |c| c.map_or(Content::Absent, Content::Is)))
            })
        });
        Ok(RepoWork {
            files,
            install_inputs,
            packages: packages.transpose()?,
        })
    }
}
