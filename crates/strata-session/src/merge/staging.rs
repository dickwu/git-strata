//! The parent's next workspace, built beside the one it has.
//!
//! It is a clone of the live workspace with the merge on top. So everything no
//! checkpoint has, such as `node_modules`, `.env` or a build cache, is in it
//! as the session left it, and a file the merge does not touch keeps its
//! times. Whatever is written to the workspace after `baseline` would be
//! missing from the clone, and stops the swap.

use std::time::SystemTime;

use serde_json::json;
use strata_apfs::{FileKind, RemoveKind};
use strata_overlay::{DEFAULT_DIRTY_CAPACITY, Merge, Overlay, Tracker, WorkspaceRef};
use strata_store::{MoveActivityPolicy, MoveBaseline, WorkspaceRecord};
use strata_types::{Code, EntryKind, OverlayEntry, RepoName, RepoPath, StrataError};

use super::sides::{Side, Sides};
use super::{PATHS_MAX, changing, listed};
use crate::move_workspace::{Mv, Prepared, held_dirs, open_files_error};
use crate::sys::{random_hex, rp};
use crate::{MOVE_STAGING_PREFIX, Result, Sessions};

/// The merge of one repo, ready to be swapped in.
pub(super) struct Built<'p> {
    pub(super) prepared: Prepared<'p>,
    pub(super) shown: Shown,
}

/// What strata sees differently because the merge changes ignore rules. The
/// files themselves are as they were.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Shown {
    /// Untracked files of the parent that are ignored now.
    pub(super) now_ignored: Vec<RepoPath>,
    /// Ignored files of the parent that are untracked now.
    pub(super) now_visible: Vec<RepoPath>,
}

impl<'a> Sessions<'a> {
    /// Build the merge of `repo`, and prove that it is what was planned. The
    /// caller holds the repo's write lock and the parent's queue. A failure
    /// takes the staging away again.
    pub(super) fn build_merged<'p>(
        &'p self,
        merge_id: u64,
        sides: &'p Sides<'p>,
        repo: &RepoName,
        merge: &Merge,
        entries: &[OverlayEntry],
        baseline: &'p MoveBaseline,
    ) -> Result<Built<'p>> {
        let found = sides.repos.get_key_value(repo);
        let (repo, side) = found.ok_or_else(|| crate::no_such_repo(repo))?;
        let (parent, ws) = (&sides.parent.manifest, &sides.parent.manifest.repos[repo]);
        let row = &sides.parent.workspaces[repo];
        let shadow_dir = self.shadow_dir(&parent.id, repo);
        let deps_dirs = self.deps_dirs(repo, side.cfg, &[&ws.base.deps])?;
        let holders = held_dirs(&ws.path, &deps_dirs, true)?;
        if !holders.is_empty() {
            return Err(open_files_error(&ws.path, holders));
        }
        self.collect_stopped_moves(&parent.id, repo, &shadow_dir)?;

        let live = self.live_move(&parent.id, repo);
        let sname = format!("{MOVE_STAGING_PREFIX}{repo}-{}", random_hex(8));
        let staging = parent.root.join(&sname);
        let started = SystemTime::now();
        let n = self.store.begin_move_with_policy(
            &parent.id,
            repo,
            &ws.base,
            &ws.head,
            &staging,
            started,
            Some(baseline),
            MoveActivityPolicy::Agent,
        )?;
        let old_admin = shadow_dir
            .join("worktrees")
            .join(row.generation.to_string());
        let prepared = Prepared {
            mv: Mv {
                session: &parent.id,
                name: repo,
                n,
                staging,
                shadow_dir,
            },
            cfg: side.cfg,
            git: side.git,
            ws: ws.path.clone(),
            root: parent.root.clone(),
            sname,
            old_admin,
            old: side.base.clone(),
            from_head: ws.head.clone(),
            to: ws.base.clone(),
            head: ws.head.clone(),
            entries: entries.to_vec(),
            deps_dirs,
            ignorecase: side.options.ignorecase,
            // What an earlier sync left open is still open.
            conflicts: row.conflicts.clone(),
            uncarried: Vec::new(),
            carried: None,
            grafts: Vec::new(),
            renewed: Vec::new(),
            consume: None,
            started,
            baseline: Some(baseline),
            agent: true,
            _live: live,
        };
        match self.fill_staging(merge_id, side, row, merge, &prepared) {
            Ok(shown) => Ok(Built { prepared, shown }),
            Err(e) => Err(self.prepare_failed(&prepared.mv, "prepare", e)),
        }
    }

    fn fill_staging(
        &self,
        merge_id: u64,
        side: &Side<'_>,
        row: &WorkspaceRecord,
        merge: &Merge,
        p: &Prepared<'_>,
    ) -> Result<Shown> {
        let Mv {
            session,
            name: repo,
            n,
            staging,
            shadow_dir,
        } = &p.mv;
        self.store.set_move_phase(session, repo, *n, "prepare")?;
        self.store.set_merge_move(merge_id, repo, *n)?;
        if !row.retained_generated.is_empty() {
            let kept = json!({ "retained_generated": row.retained_generated });
            self.store
                .record_sync_resolution(session, repo, *n, &kept)?;
        }
        self.seams.hit("merge.prepare", Some(repo))?;
        let at = rp(p.sname.clone());
        strata_apfs::clone_tree_rooted(&p.ws, &p.root, &at)?;
        // The clone's gitfile names the admin directory of the workspace.
        strata_apfs::remove_rooted(staging, &rp(".git"), RemoveKind::File)?;
        strata_overlay::project(self.store, &merge.apply, staging)?;
        let shadow = side.git.shadow_at(shadow_dir)?;
        side.git
            .attach_worktree(&shadow, *n, &p.head, staging, &p.ws)?;
        let shown = self.verify_staging(side, merge, p)?;
        strata_apfs::full_fsync(&strata_apfs::open_rooted(&p.root, &at)?)?;
        strata_apfs::full_fsync(&strata_apfs::open_root(&p.root)?)?;
        Ok(shown)
    }

    /// The staging holds the merge, file by file. Its index is made to name
    /// what the merge has staged, as the index of every new workspace is.
    fn verify_staging(&self, side: &Side<'_>, merge: &Merge, p: &Prepared<'_>) -> Result<Shown> {
        let staging = &p.mv.staging;
        let at = WorkspaceRef {
            session: p.mv.session,
            repo: p.mv.name,
            root: staging,
            config: side.cfg,
            git: side.git,
            store: self.store,
        };
        let index = side.git.read_index(&p.ws)?;
        let staged = merge.overlay.entries.iter().filter(|e| match &e.kind {
            EntryKind::Added { .. } => true,
            // An entry does not say whether the new name of a file is staged.
            EntryKind::Renamed { .. } => index.is_tracked(&e.path),
            _ => false,
        });
        // One that is gone went after the capture. That is told below.
        let is_there = |path: &RepoPath| {
            strata_apfs::attrs_of(staging, path)
                .is_ok_and(|a| matches!(a.kind, FileKind::File | FileKind::Symlink { .. }))
        };
        let staged = staged.filter(|e| is_there(&e.path));
        let staged: Vec<RepoPath> = staged.map(|e| e.path.clone()).collect();
        side.git.track(staging, &staged)?;
        let mut tracker = Tracker::new(staging, DEFAULT_DIRTY_CAPACITY);
        let mut look = || -> Result<Overlay> {
            Ok(strata_overlay::compute(&at, &side.base, &mut tracker, None)?.overlay)
        };
        let mut seen = look()?;

        // What the fork brings must not get lost behind an ignore rule that
        // only the parent has.
        let want = merge.overlay.states();
        let brought = merge.apply.states();
        let shown = seen.states();
        let hidden = brought.iter();
        let hidden = hidden.filter(|(path, state)| state.is_some() && !shown.contains_key(*path));
        let hidden = hidden.filter(|(path, _)| want.contains_key(*path));
        let hidden: Vec<RepoPath> = hidden.map(|(path, _)| (*path).clone()).collect();
        if !hidden.is_empty() {
            side.git.track(staging, &hidden)?;
            seen = look()?;
        }

        let have = seen.states();
        let mut out = Shown::default();
        let (mut differ, mut late) = (Vec::new(), Vec::new());
        for path in merge.overlay.differs_from(&seen) {
            match (want.get(path), have.get(path)) {
                _ if brought.contains_key(path) => differ.push(path),
                (Some(Some(_)), None) if is_there(path) => {
                    out.now_ignored.push(path.clone());
                }
                (None, Some(Some(_))) => out.now_visible.push(path.clone()),
                _ => late.push(path),
            }
        }
        // What the merge leaves alone is in the clone as the workspace had it.
        // Another state than the captured one was written in between.
        if !late.is_empty() {
            let changed = (p.mv.name.clone(), listed(&late));
            return Err(changing(p.mv.session, [changed]));
        }
        if differ.is_empty() {
            return Ok(out);
        }
        let message = format!(
            "the merged workspace of {} is not what the merge made ({} paths differ)",
            p.mv.name,
            differ.len()
        );
        Err(StrataError::new(Code::Corrupt, message).with_detail(json!({
            "reason": "merge_state",
            "repo": p.mv.name,
            "count": differ.len(),
            "paths": &differ[..differ.len().min(PATHS_MAX)],
        })))
    }
}
