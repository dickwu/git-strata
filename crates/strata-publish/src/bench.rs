//! Where the checks of a comparison run (publish.md, "Checks of a
//! comparison").
//!
//! A state of a session is put together in one private directory, all its
//! repos side by side, and its checks run there; then the next state takes
//! the same place. So nothing a check derives from its own path differs
//! between two states. Each repo is what a publish would stage: the sealed
//! base with its dependencies, the changes on top, and a git repository of
//! its own that has them staged.
//!
//! No workspace is read or written, and nothing is ever installed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use strata_session::RepoState;
use strata_types::{Code, DepsSetId, RepoPath, StrataError};

use crate::check::{CHECK_TMP_DIR, check_tmp_dir};
use crate::siblings::{Supply, clone_supplies};
use crate::stage::remove_layout;
use crate::timed::{self, CheckRun, Site};
use crate::{Ctx, Result};

/// Where it is under the strata root. No session has such a name.
pub const BENCH_DIR: &str = "sessions/.strata-compare";
/// What a check prints. Like [`CHECK_TMP_DIR`] it cannot be a repo's name.
const OUTPUT: &str = "+output";

/// The place for one state.
pub struct Bench {
    root: PathBuf,
    dir: PathBuf,
}

fn rel() -> RepoPath {
    RepoPath::try_from(BENCH_DIR.to_owned()).expect("a plain relative path")
}

impl Bench {
    /// Remove what a comparison that was cut off left behind. The caller makes
    /// sure that none is running.
    pub fn clear(root: &Path) -> Result<()> {
        remove_layout(root, &rel())
    }

    /// An empty place under the strata root `root`.
    pub fn open(root: &Path) -> Result<Bench> {
        Bench::clear(root)?;
        strata_apfs::mkdir_rooted(root, &rel(), 0o700, true)?;
        Ok(Bench {
            root: root.to_owned(),
            dir: root.join(BENCH_DIR),
        })
    }

    /// Put `ctx.repo` in its place. Gives the dependency set that is there
    /// now, `None` when no set is sealed for the install inputs the state has.
    pub fn place(&self, ctx: &Ctx, at: &RepoState) -> Result<Option<DepsSetId>> {
        let repo = ctx.repo.as_str();
        let worktree = self.dir.join(repo);
        let from = ctx.store.base_dir(&at.base);
        strata_apfs::clone_tree_rooted(&from, &self.dir, &RepoPath::try_from(repo.to_owned())?)?;
        strata_overlay::project(ctx.store, &at.changes, &worktree)?;
        let gitdir = self.dir.join(format!(".git-{repo}"));
        ctx.git.attach_staging(&worktree, &gitdir, &at.head)?;
        let changed: Vec<RepoPath> = at.changes.states().into_keys().cloned().collect();
        ctx.git.stage(&worktree, &changed)?;
        fit_deps(ctx, at, &worktree)
    }

    /// Put the siblings beside the repos that the session does not have.
    pub fn supply(&self, siblings: &[Supply]) -> Result<()> {
        clone_supplies(siblings, &self.dir).map_err(|missing| missing.cause)
    }

    /// Run every configured check of `ctx.repo`, also after one that failed.
    /// `None`: `stop` ended them, and there is no result.
    pub fn check(
        &self,
        ctx: &Ctx,
        limit: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<CheckRun>>> {
        ctx.cfg.validate_commands()?;
        let cwd = self.dir.join(ctx.repo.as_str());
        let tmp = check_tmp_dir(&cwd).map_err(|e| {
            let at = self.dir.join(CHECK_TMP_DIR);
            strata_apfs::classify_io_error(&e, strata_apfs::IoSide::Write, &at)
        })?;
        let site = Site {
            cwd: &cwd,
            tmp: &tmp,
            output: &self.dir.join(OUTPUT),
        };
        let checks = ctx.cfg.checks.iter();
        checks
            .map(|line| timed::run(ctx.cfg, line, &site, limit, stop))
            .collect()
    }

    /// Take the place down.
    pub fn close(self) -> Result<()> {
        Bench::clear(&self.root)
    }
}

/// The base brings the dependencies it was sealed with. A state whose install
/// inputs are others gets the set that is sealed for those, if there is one.
fn fit_deps(ctx: &Ctx, at: &RepoState, worktree: &Path) -> Result<Option<DepsSetId>> {
    let wanted = strata_deps::facts_of(ctx.deps, worktree)?;
    let sealed = &at.base.deps;
    let has = strata_deps::find_set(ctx.store, ctx.repo, sealed)?.ok_or_else(|| {
        let message = format!("dependency set {sealed} of {} is missing", ctx.repo);
        StrataError::new(Code::Corrupt, message)
            .with_detail(json!({ "reason": "deps_set_missing", "deps": sealed }))
    })?;
    if wanted.inputs_hash == has.inputs_hash {
        return Ok(Some(has.id));
    }
    let Some(id) = wanted.set else {
        return Ok(None);
    };
    let Some(mut fits) = strata_deps::find_set(ctx.store, ctx.repo, &id)? else {
        return Ok(None);
    };
    for dir in &has.dirs {
        remove_layout(worktree, dir)?;
    }
    let vacant = |dir: &RepoPath| std::fs::symlink_metadata(worktree.join(dir.as_str())).is_err();
    fits.dirs.retain(vacant);
    strata_deps::clone_into(ctx.store, &fits, worktree)?;
    Ok(Some(fits.id))
}
