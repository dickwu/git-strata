//! Main-sync T4: prepare immutable input keys without locks, then reconcile
//! against a re-read tip under the caller's repo lock. Locked helpers never
//! acquire that lock (including observation and settlement).

use crate::{Ctx, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;
use strata_deps::{self as deps, ProposalState};
use strata_store::{
    DepsAutoState, Health, Lifecycle, MoveState, PendingChange, PendingSource, ProposalDecision,
    SessionRecord,
};
use strata_types::{Code, CommitOid, DepsSetId, StrataError, SyncDeps, TreeOid};

static NEXT_EXPORT: AtomicU64 = AtomicU64::new(0);

/// A private temporary export under daemon state, removed on every exit.
/// The parent is exclusively created before any export; cleanup owns only it.
#[derive(Debug)]
pub struct TempTree {
    root: PathBuf,
}
impl TempTree {
    pub fn new(root: &Path) -> Result<Self> {
        let parent = root.join("daemon/main-follow");
        fs::create_dir_all(&parent).map_err(|e| io(e, &parent))?;
        loop {
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let root = parent.join(format!(
                "{}-{stamp}-{}",
                std::process::id(),
                NEXT_EXPORT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&root) {
                Ok(()) => return Ok(Self { root }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io(e, &root)),
            }
        }
    }
    pub fn path(&self) -> PathBuf {
        self.root.join("tree")
    }
    pub fn export(ctx: &deps::Ctx, tree: &TreeOid) -> Result<Self> {
        let tmp = Self::new(&ctx.paths.root)?;
        // Use checkout-direction conversions exactly as ensure_base/ensure_target.
        // gitio currently exposes only full-tree canonical export; raw blobs
        // would produce a different key for CRLF, filters, or encodings.
        ctx.git.export_tree(tree, &tmp.path())?;
        Ok(tmp)
    }
}
impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn io(e: std::io::Error, p: &Path) -> StrataError {
    strata_apfs::classify_io_error(&e, strata_apfs::IoSide::Write, p)
}

#[derive(Clone, Debug)]
pub struct PreparedMain {
    pub head: CommitOid,
    pub tree: TreeOid,
    pub inputs: String,
    pub deps: DepsSetId,
    // Keep the checkout-converted export for the background preview. Do
    // not build or register a base just to inspect an incoming edit.
    export: Arc<TempTree>,
    preview: OnceLock<Result<strata_overlay::Base>>,
}

impl PreparedMain {
    pub(crate) fn preview_base(&self, ctx: &deps::Ctx) -> Result<&strata_overlay::Base> {
        self.preview
            .get_or_init(|| {
                let dir = self.export.path();
                let manifest = strata_overlay::build_manifest(&dir, &self.tree, ctx.cfg)?;
                Ok(strata_overlay::Base {
                    r#gen: strata_types::BaseGen {
                        repo: ctx.repo.clone(),
                        tree: self.tree.clone(),
                        deps: self.deps.clone(),
                    },
                    dir,
                    manifest: Arc::new(manifest),
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

pub fn prepare_at(ctx: &deps::Ctx, head: &CommitOid) -> Result<PreparedMain> {
    let tree = ctx.git.tree_of(head)?;
    let export = TempTree::export(ctx, &tree)?;
    let (inputs, deps) = deps::key_of(ctx, &export.path())?;
    Ok(PreparedMain {
        head: head.clone(),
        tree,
        inputs,
        deps,
        export: Arc::new(export),
        preview: OnceLock::new(),
    })
}

pub fn prepare(ctx: &deps::Ctx) -> Result<Option<PreparedMain>> {
    if !ctx.cfg.follow_main() || ctx.cfg.publish.branch != ctx.cfg.default_branch {
        return Ok(None);
    }
    deps::main_tip(ctx.cfg, ctx.git)?
        .map(|h| prepare_at(ctx, &h))
        .transpose()
}

pub fn reconcile(ctx: &Ctx) -> Result<()> {
    reconcile_deps(ctx.deps)
}
pub fn reconcile_deps(ctx: &deps::Ctx) -> Result<()> {
    let Some(p) = prepare(ctx)? else {
        return Ok(());
    };
    ctx.locks
        .with_write(ctx.repo, &mut || reconcile_locked(ctx, &p))??;
    Ok(())
}

/// A sealed set recovers a failed automatic attempt, regardless of who sealed it.
pub fn refresh_ready(ctx: &deps::Ctx) -> Result<()> {
    if ctx.cfg.sync.deps != SyncDeps::Apply {
        return Ok(());
    }
    for p in deps::open_proposals(ctx.store, Some(ctx.repo))?
        .into_iter()
        .filter(|p| p.state == ProposalState::Pending)
    {
        if deps::find_set(ctx.store, ctx.repo, &p.to)?.is_some()
            && ctx
                .store
                .deps_auto(p.id)?
                .is_none_or(|a| a.state != DepsAutoState::Ready)
        {
            ctx.store
                .set_deps_auto(p.id, DepsAutoState::Ready, None, SystemTime::now())?;
        }
    }
    Ok(())
}

pub fn install_failed(ctx: &deps::Ctx, target: &DepsSetId) -> Result<bool> {
    if deps::find_set(ctx.store, ctx.repo, target)?.is_some() {
        return Ok(false);
    }
    for p in deps::open_proposals(ctx.store, Some(ctx.repo))? {
        if p.state == ProposalState::Pending
            && p.to == *target
            && ctx
                .store
                .deps_auto(p.id)?
                .is_some_and(|a| a.state == DepsAutoState::InstallFailed)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `resolve_move` retains the scene JSON as history; see
/// [`strata_store::Store::workspace_scene_live`].
pub(crate) fn workspace_has_scene(
    store: &strata_store::Store,
    session: &strata_types::SessionId,
    repo: &strata_types::RepoName,
    scene: bool,
) -> Result<bool> {
    store.workspace_scene_live(session, repo, scene)
}

/// Caller holds the repo lock. No helper on this path takes it again.
pub fn reconcile_locked(ctx: &deps::Ctx, p: &PreparedMain) -> Result<()> {
    if !ctx.cfg.follow_main()
        || ctx.cfg.publish.branch != ctx.cfg.default_branch
        || deps::main_tip(ctx.cfg, ctx.git)?.as_ref() != Some(&p.head)
    {
        return Ok(());
    }
    // Once per pass, so the key includes fresh config/toolchain identity and is
    // shared by every workspace on this tip. Refresh also repairs ObserveFailed.
    deps::observe_main_locked(ctx, &p.tree, &p.head, &p.inputs, &p.deps)?;
    refresh_ready(ctx)?;
    let apply = ctx.cfg.sync.deps == SyncDeps::Apply;
    let failed = install_failed(ctx, &p.deps)?;
    let fixed = ctx.store.fixed_bases()?;
    // One write for all sessions. A write can have to wait for the store, and
    // the caller keeps the repo from everyone else meanwhile.
    let mut changes = Vec::new();
    let decided: Result<()> = ctx.store.sessions()?.iter().try_for_each(|rec| {
        if fixed.is_fixed(&rec.manifest.id) {
            return Ok(());
        }
        if let Some(change) = pending_change(ctx, p, rec, apply, failed)? {
            changes.push((rec.manifest.id.clone(), change));
        }
        Ok(())
    });
    // A session that fails takes nothing from those before it.
    let written = ctx
        .store
        .change_pending(ctx.repo, &changes, SystemTime::now());
    decided.and(written)?;
    settle_auto(ctx)
}

/// What the tip `p` changes in the pending row of `rec`'s workspace. Under the
/// repo lock, which the caller keeps until the change is written.
fn pending_change(
    ctx: &deps::Ctx,
    p: &PreparedMain,
    rec: &SessionRecord,
    apply: bool,
    failed: bool,
) -> Result<Option<PendingChange>> {
    let id = &rec.manifest.id;
    let (Some(ws), Some(state)) = (
        rec.manifest.repos.get(ctx.repo),
        rec.workspaces.get(ctx.repo),
    ) else {
        return Ok(None);
    };
    if rec.lifecycle != Lifecycle::Active
        || !ws.tracked
        || state.health != Health::Ok
        || rec.scene.is_some()
        || workspace_has_scene(ctx.store, id, ctx.repo, state.scene.is_some())?
        || ctx.store.move_intents(id)?.iter().any(|m| {
            m.repo == *ctx.repo && matches!(m.state, MoveState::Preparing | MoveState::Swapping)
        })
    {
        return Ok(None);
    }
    if let Some(row) = ctx.store.rebase_pending_of(id, ctx.repo)? {
        if row.to_deps.is_some()
            && row.head.as_deref() == Some(p.head.as_str())
            && ws.head == p.head
        {
            if !apply
                || ws.base.deps == p.deps
                || failed
                || deps::classify_rollout(ctx, id, ws, &p.inputs)?.is_some()
            {
                return Ok(Some(PendingChange::Drop { rev: row.rev }));
            }
            ensure_owner(ctx, ws, p)?;
            if row.to_deps.as_ref() != Some(&p.deps) {
                return Ok(Some(PendingChange::ToDeps {
                    rev: row.rev,
                    to_deps: Some(p.deps.clone()),
                }));
            }
        } else if row.source != PendingSource::Replay
            && !row.unpushed
            && row.reason != "publish_unfinished"
            && let Some(head) = row
                .head
                .as_ref()
                .and_then(|h| CommitOid::try_from(h.clone()).ok())
            && head != p.head
            && ctx.git.is_ancestor(&head, &p.head)?
        {
            let keep_backoff = matches!(
                row.reason.as_str(),
                "open_files" | "recent_writes" | "conflicts"
            );
            crate::seams::hit(ctx.git, crate::seams::Point::BeforeMainTarget);
            return Ok(Some(PendingChange::Retarget {
                rev: row.rev,
                head: p.head.clone(),
                tree: p.tree.clone(),
                from: ws.base.clone(),
                keep_backoff,
            }));
        }
        return Ok(None);
    }
    let to_deps = if ws.head == p.head {
        if !apply
            || ws.base.deps == p.deps
            || failed
            || deps::classify_rollout(ctx, id, ws, &p.inputs)?.is_some()
        {
            return Ok(None);
        }
        ensure_owner(ctx, ws, p)?;
        Some(p.deps.clone())
    } else if ctx.git.is_ancestor(&ws.head, &p.head)? {
        None
    } else {
        return Ok(None);
    };
    crate::seams::hit(ctx.git, crate::seams::Point::BeforeMainTarget);
    Ok(Some(PendingChange::Enroll {
        from: ws.base.clone(),
        head: p.head.clone(),
        tree: p.tree.clone(),
        to_deps,
    }))
}

// An observation with an already-current deps_main (or no previous record)
// need not create a Pending. Residue still needs an owner before its row exists.
fn ensure_owner(
    ctx: &deps::Ctx,
    ws: &strata_types::WorkspaceState,
    p: &PreparedMain,
) -> Result<()> {
    if deps::find_set(ctx.store, ctx.repo, &p.deps)?.is_some()
        || deps::open_proposals(ctx.store, Some(ctx.repo))?
            .iter()
            .any(|q| q.state == ProposalState::Pending && q.to == p.deps)
    {
        return Ok(());
    }
    let pinned = deps::find_set(ctx.store, ctx.repo, &ws.base.deps)?.ok_or_else(|| {
        StrataError::new(Code::Corrupt, "residue workspace has no sealed pinned set")
    })?;
    deps::propose(
        ctx,
        deps::ProposeArgs {
            origin: deps::ProposalOrigin::Main,
            from: ws.base.deps.clone(),
            from_inputs: pinned.inputs_hash,
            from_head: Some(ws.head.clone()),
            to: p.deps.clone(),
            to_inputs: p.inputs.clone(),
            tree: Some(p.tree.clone()),
            head: Some(p.head.clone()),
        },
    )?;
    Ok(())
}

/// A parked local base stays out of the rollout. A publish or replay can
/// instead owe a move across histories, so check its committed target too.
fn needs_proposal(ctx: &deps::Ctx, s: &SessionRecord, p: &deps::Proposal) -> Result<bool> {
    let Some(ws) = s.manifest.repos.get(ctx.repo) else {
        return Ok(false);
    };
    if !ws.tracked || ws.base.deps == p.to {
        return Ok(false);
    }
    let Some(head) = &p.head else {
        return Ok(true);
    };
    // A rewrite can detach a workspace from the new tip. A base on
    // the previous line still counts, even before its move is enrolled.
    if ctx.git.is_ancestor(&ws.head, head)? {
        return Ok(true);
    }
    if let Some(from) = &p.from_head
        && ctx.git.is_ancestor(&ws.head, from)?
    {
        return Ok(true);
    }
    let Some(row) = ctx.store.rebase_pending_of(&s.manifest.id, ctx.repo)? else {
        return Ok(false);
    };
    // Main-source rows cannot cross histories (pending::stale). A plan
    // without a committed target has no move to attempt yet.
    if row.source == PendingSource::Main
        || row.from_tree != ws.base.tree.as_str()
        || row.from_deps != ws.base.deps.as_str()
    {
        return Ok(false);
    }
    let Some(target) = row.head else {
        return Ok(false);
    };
    let target = CommitOid::try_from(target)?;
    ctx.git.is_ancestor(&target, head)
}

/// Caller holds the repo lock. Unknown/Creating/scene workspaces count.
pub fn settle_auto(ctx: &deps::Ctx) -> Result<()> {
    if ctx.cfg.sync.deps == SyncDeps::Apply {
        refresh_ready(ctx)?;
    }
    let sessions = ctx.store.sessions()?;
    let fixed = ctx.store.fixed_bases()?;
    for p in deps::open_proposals(ctx.store, Some(ctx.repo))?
        .into_iter()
        .filter(|p| p.state == ProposalState::Pending)
    {
        if deps::find_set(ctx.store, ctx.repo, &p.to)?.is_some()
            && !sessions.iter().any(|s| {
                s.lifecycle != Lifecycle::Removed
                    && !fixed.is_fork(&s.manifest.id)
                    // An unreadable history or pending row cannot prove completion.
                    && needs_proposal(ctx, s, &p).unwrap_or(true)
            })
        {
            // Apply-mode records the automatic decision; confirm-mode only
            // marks Applied when nobody is left off `to` (nothing to approve).
            if ctx.cfg.sync.deps == SyncDeps::Apply {
                ctx.store.auto_applied(p.id, SystemTime::now())?;
            } else {
                ctx.store
                    .decide_proposal(p.id, ProposalDecision::Applied, SystemTime::now())?;
            }
        }
    }
    Ok(())
}
