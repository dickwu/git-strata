//! Where the checks of a comparison run (publish.md, "Checks of a
//! comparison").
//!
//! A state of a session is put together in one private directory, all its
//! repos side by side, and the checks of one repo run there; then the next
//! state, or the next repo, takes the same place. So nothing a check derives
//! from its own path differs between two states, and no check sees what those
//! of another repo left behind. Each repo is what a publish would stage: the
//! sealed base with its dependencies, the changes on top, and a git repository
//! of its own that has them staged.
//!
//! No workspace is read or written, and nothing is ever fetched or installed.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_apfs::{FileKind, IoSide};
use strata_session::{RepoState, WorkState};
use strata_types::{Code, DepsSetId, RepoName, RepoPath, StrataError};

use crate::check::{CHECK_TMP_DIR, check_tmp_dir};
use crate::siblings::{Supply, clone_supplies};
use crate::stage::remove_layout;
use crate::timed::{self, CheckRun, Site};
use crate::{Ctx, Result};

/// Where it is under the strata root. No session has such a name.
pub const BENCH_DIR: &str = "sessions/.strata-compare";
/// What a check prints. Like [`CHECK_TMP_DIR`] it cannot be a repo's name.
const OUTPUT: &str = "+output";

/// The place for the checks of one repo in one state. It goes when this is
/// dropped.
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

    /// Put `ctx.repo` in its place. Gives the dependency set that is there now,
    /// `None` when no set is sealed for the install inputs the state has.
    pub fn place(&self, ctx: &Ctx, at: &RepoState) -> Result<Option<DepsSetId>> {
        let repo = ctx.repo.as_str();
        let worktree = self.dir.join(repo);
        let from = ctx.store.base_dir(&at.base);
        strata_apfs::clone_tree_rooted(&from, &self.dir, &RepoPath::try_from(repo.to_owned())?)?;
        renew(&worktree, &ctx.cfg.deps_dirs)?;
        strata_overlay::project(ctx.store, &at.changes, &worktree)?;
        let gitdir = self.dir.join(format!(".git-{repo}"));
        ctx.git.attach_staging(&worktree, &gitdir, &at.head)?;
        let own: Vec<RepoPath> = at.changes.states().into_keys().cloned().collect();
        ctx.git.stage(&worktree, &own)?;
        fit_deps(ctx, at, &worktree)
    }

    /// Put the siblings that the session does not have beside its repos.
    pub fn supply(&self, ctx: &Ctx, siblings: &[Supply]) -> Result<()> {
        clone_supplies(siblings, &self.dir).map_err(|missing| missing.cause)?;
        for Supply { repo, .. } in siblings {
            let (cfg, _) = ctx.sessions.repo_handles(repo)?;
            renew(&self.dir.join(repo.as_str()), &cfg.deps_dirs)?;
        }
        Ok(())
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
            strata_apfs::classify_io_error(&e, IoSide::Write, &at)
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
}

impl Drop for Bench {
    fn drop(&mut self) {
        // What stays is cleared before the next one, or reported then.
        if let Err(e) = Bench::clear(&self.root) {
            tracing::warn!(error = %e.message, "the place of a comparison could not be removed");
        }
    }
}

/// Give everything in the copy of a base the time of this moment, except for
/// the dependencies. The copy has the times of the base. But a build cache that
/// is somewhere else, such as cargo's `build.target-dir`, outlives the place. To
/// that, a file would look older than what another state, or an earlier
/// comparison, built from its own version of it, and the check would run what
/// was built there.
fn renew(copy: &Path, deps_dirs: &[RepoPath]) -> Result<()> {
    let ours = |path: &Path| deps_dirs.iter().all(|dir| path != Path::new(dir.as_str()));
    let mut paths = vec![copy.to_owned()];
    for entry in strata_apfs::walk(copy, &ours) {
        let (path, attrs) = entry?;
        if matches!(attrs.kind, FileKind::File | FileKind::Dir) {
            paths.push(copy.join(path.as_str()));
        }
    }
    let now = SystemTime::now();
    for path in &paths {
        let set = File::open(path).and_then(|file| file.set_modified(now));
        set.map_err(|e| strata_apfs::classify_io_error(&e, IoSide::Write, path))?;
    }
    Ok(())
}

/// The siblings that the checks of `ctx.repo` need and `state` does not have,
/// each as its main tip is known here. A publish fetches them and builds their
/// bases; for a comparison the base has to be there.
pub fn ready_siblings(ctx: &Ctx, state: &WorkState) -> Result<Vec<Supply>> {
    let needed: BTreeSet<&RepoName> = ctx.cfg.check_siblings.iter().collect();
    let mut ready = Vec::new();
    let mut missing = Vec::new();
    for repo in needed.into_iter().filter(|r| !state.contains_key(*r)) {
        let (cfg, git) = ctx.sessions.repo_handles(repo)?;
        let tip = strata_deps::main_tip(cfg, git)?;
        let base = tip.map(|tip| ctx.sessions.ready_base(repo, &tip));
        match base.transpose()?.flatten() {
            Some(base) => ready.push(Supply {
                repo: repo.clone(),
                src: ctx.store.base_dir(&base),
            }),
            None => missing.push(repo.as_str()),
        }
    }
    if missing.is_empty() {
        return Ok(ready);
    }
    let message = format!(
        "the checks of {} need {} beside it, and no base of the main tip is built; a comparison builds none, but a session with it does",
        ctx.repo,
        missing.join(", ")
    );
    Err(
        StrataError::new(Code::InvalidInput, message).with_detail(json!({
            "reason": "siblings_not_built",
            "repo": ctx.repo,
            "missing": missing,
            "fix": format!("git-strata new --repo {}", missing.join(" --repo ")),
        })),
    )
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
