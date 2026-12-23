//! `track` (§5.7): files of a workspace put into its own index.

use std::path::Path;

use serde_json::json;
use strata_types::{Code, RepoPath};

use crate::command::{ATTACH_TIMEOUT, Opts, failed};
use crate::err::{errd, path_str};
use crate::{Git, Result};

impl Git {
    /// Add `paths` of a strata workspace to its index as they are on disk,
    /// ignored or not, the way `git add --force` would: clean filters apply
    /// and the objects land in the workspace's shadow repository. Everything
    /// else in the index stays. For a workspace nobody works in yet: a git
    /// command running there at the same time makes one of the two fail on
    /// the index lock.
    pub fn track(&self, worktree: &Path, paths: &[RepoPath]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let loc = self.locate(worktree)?;
        if loc.human {
            return Err(errd(
                Code::InvalidInput,
                format!("{} is not a strata workspace", worktree.display()),
                json!({ "reason": "human-worktree", "path": path_str(worktree) }),
            ));
        }
        let index = loc.gitdir.join("index");
        let mut list = Vec::new();
        for p in paths {
            list.extend_from_slice(p.as_str().as_bytes());
            list.push(0);
        }
        let mut cmd = self.tree_command(&loc.gitdir, worktree, Some(&index));
        cmd.args(["-c", "core.splitIndex=false"]);
        cmd.args(["update-index", "--add", "--replace", "-z", "--stdin"]);
        let opts = Opts::default().stdin(list).timeout(ATTACH_TIMEOUT);
        let out = self.run(cmd, opts)?;
        if !out.ok() {
            return Err(failed("update-index --add", &out));
        }
        Ok(())
    }
}
