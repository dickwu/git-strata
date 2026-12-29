//! `move_workspace` (§5.7): move a workspace to a new base generation and
//! head, source and dependencies together, with one atomic directory swap.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use strata_apfs::RenameMode;
use strata_deps::OpenFile;
use strata_gitio::Git;
use strata_overlay::{Base, Overlay, RebaseOptions, WorkspaceRef};
use strata_store::{Health, Lifecycle, MoveBaseline, MoveIntent, MoveState};
use strata_types::{
    BaseGen, CheckpointId, CheckpointReason, Code, CommitOid, DepsSetId, OverlayEntry, RepoConfig,
    RepoId, RepoName, RepoPath, RetainedGenerated, SessionId, StrataError,
};

use crate::carry::{Carried, Carry};
use crate::graft::Grafted;
use crate::new::pin_ref;
use crate::observe::Observed;
use crate::scene::{Scene, SceneOp, cause_of, unknown_error};
use crate::seams::is_stop;
use crate::status::{no_such_session, non_empty_dir};
use crate::sys::{lstat, random_hex, rp};
use crate::{MOVE_STAGING_PREFIX, Result, Sessions};

/// What a move did (§5.7 step 21).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveReport {
    pub session: SessionId,
    pub repo: RepoName,
    pub from: BaseGen,
    pub from_head: CommitOid,
    pub to: BaseGen,
    pub head: CommitOid,
    /// The `BeforeRollout` checkpoint; None when nothing moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointId>,
    pub dropped: Vec<RepoPath>,
    pub conflicts: Vec<RepoPath>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_generated: Vec<RetainedGenerated>,
    pub lww: Vec<RepoPath>,
    /// Ignored entries left in the old tree (§5.7.1).
    pub uncarried: Vec<RepoPath>,
    /// The old tree, kept in place (in use, changed, or holding uncarried
    /// content).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_tree: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Value>,
}

fn invalid(reason: &str, message: String, mut detail: Map<String, Value>) -> StrataError {
    detail.insert("reason".into(), json!(reason));
    StrataError::new(Code::InvalidInput, message).with_detail(Value::Object(detail))
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub(crate) fn set_detail(e: &mut StrataError, key: &str, v: Value) {
    match &mut e.detail {
        Some(Value::Object(m)) => {
            m.insert(key.into(), v);
        }
        _ => e.detail = Some(json!({ key: v })),
    }
}

fn exists(p: &Path) -> bool {
    matches!(lstat(p), Ok(Some(_)))
}

/// Removes the in-progress mark on return, including on a panic.
pub(crate) struct LiveMove<'s> {
    set: &'s std::sync::Mutex<BTreeSet<(SessionId, RepoName)>>,
    key: (SessionId, RepoName),
}

impl Drop for LiveMove<'_> {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .remove(&self.key);
    }
}

/// One move in progress: what the failure paths need.
pub(crate) struct Mv<'m> {
    pub(crate) session: &'m SessionId,
    pub(crate) name: &'m RepoName,
    pub(crate) n: u64,
    pub(crate) staging: PathBuf,
    pub(crate) shadow_dir: PathBuf,
}

/// A move whose staging is built. What is left is to look at the workspace
/// once more ([`Sessions::recheck`]) and to swap ([`Sessions::swap_in`]).
pub(crate) struct Prepared<'p> {
    pub(crate) mv: Mv<'p>,
    pub(crate) cfg: &'p RepoConfig,
    pub(crate) git: &'p Git,
    pub(crate) ws: PathBuf,
    pub(crate) root: PathBuf,
    /// The staging's name in `root`.
    pub(crate) sname: String,
    /// The admin dir of the generation that is replaced.
    pub(crate) old_admin: PathBuf,
    pub(crate) old: Base,
    pub(crate) from_head: CommitOid,
    pub(crate) to: BaseGen,
    pub(crate) head: CommitOid,
    /// The workspace's changes in the checkpoint taken before the move.
    pub(crate) entries: Vec<OverlayEntry>,
    pub(crate) deps_dirs: Vec<RepoPath>,
    pub(crate) ignorecase: bool,
    /// What the workspace has to say about the move once it is in place.
    pub(crate) conflicts: Vec<RepoPath>,
    /// Ignored entries that stay in the old tree, and those that were taken
    /// over. No record of these: judged by the start of the move.
    pub(crate) uncarried: Vec<RepoPath>,
    pub(crate) carried: Option<Carried>,
    /// Seed caches that the swap renames into the new tree.
    pub(crate) grafts: Vec<RepoPath>,
    /// Files that a build has to take for changed.
    pub(crate) renewed: Vec<RepoPath>,
    pub(crate) consume: Option<u64>,
    pub(crate) started: SystemTime,
    /// What nothing in the workspace may be newer than, except in an
    /// `Explicit` move.
    pub(crate) baseline: Option<&'p MoveBaseline>,
    /// With a baseline: an agent asked for the move, not the daemon.
    pub(crate) agent: bool,
    pub(crate) _live: LiveMove<'p>,
}

/// The tree a swap replaced, while something in it is still needed.
pub(crate) struct Swapped {
    pub(crate) old_tree: Option<PathBuf>,
    pub(crate) old_holders: Vec<OpenFile>,
    /// Of `Prepared::grafts`, those that are still in the old tree.
    pub(crate) left: Vec<RepoPath>,
}

#[derive(Clone, Copy)]
struct AgentMove<'a> {
    options: &'a RebaseOptions,
    kept: &'a [RepoPath],
}

impl Sessions<'_> {
    /// The configured repo whose main checkout has this RepoId.
    pub fn repo_name(&self, repo: &RepoId) -> Result<RepoName> {
        let gits = match self.catalog {
            Some(c) => c.gits()?,
            None => self.gits,
        };
        for (name, git) in gits {
            if git.repo_id() == *repo {
                return Ok(name.clone());
            }
        }
        Err(StrataError::new(
            Code::NoSuchRepo,
            format!("no configured repo has id {repo}"),
        )
        .with_detail(json!({ "repo_id": repo })))
    }

    /// The set of in-process moves, for status (§5.5 step 2.9).
    pub(crate) fn is_live_move(&self, session: &SessionId, repo: &RepoName) -> bool {
        self.live_moves
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .contains(&(session.clone(), repo.clone()))
    }

    /// Mark a move of `repo` as one this process works on.
    pub(crate) fn live_move(&self, session: &SessionId, repo: &RepoName) -> LiveMove<'_> {
        let key = (session.clone(), repo.clone());
        self.live_moves
            .lock()
            .unwrap_or_else(|x| x.into_inner())
            .insert(key.clone());
        LiveMove {
            set: &self.live_moves,
            key,
        }
    }

    /// §5.7. The caller holds `repo`'s write lock and built `new_base`.
    pub fn move_workspace(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
    ) -> Result<MoveReport> {
        self.move_workspace_consuming(session, repo, new_base, head, None)
    }

    /// Dependency rollout/switch moves must preserve every base commit.
    pub fn move_workspace_checked(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
        require_descends: bool,
    ) -> Result<MoveReport> {
        self.move_inner(
            session,
            repo,
            new_base,
            head,
            None,
            None,
            None,
            require_descends,
        )
    }

    /// [`Sessions::move_workspace`] that consumes the `rebase_pending` row
    /// of rev `consume` in the finishing transaction (rm-followups §1.6
    /// rule 6).
    pub fn move_workspace_consuming(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
        consume: Option<u64>,
    ) -> Result<MoveReport> {
        self.move_inner(session, repo, new_base, head, consume, None, None, false)
    }

    /// An `Auto` move (rm-followups §1.4 G4): [`Sessions::move_workspace_consuming`]
    /// that persists G2's activity snapshot `baseline` with the intent,
    /// re-applies the G3 conflict rule to the real rebase before the intent,
    /// re-proves the baseline and scans holders of the whole workspace and
    /// staging at step 14, and keeps (never retires) an old tree changed
    /// since the baseline. A deferral is `Busy` with
    /// `detail.reason = "auto_deferred"` and `detail.defer = {reason, detail}`
    /// (see [`auto_deferral`]).
    pub fn move_workspace_auto(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
        consume: Option<u64>,
        baseline: &strata_store::MoveBaseline,
    ) -> Result<MoveReport> {
        let name = self.repo_name(repo)?;
        let require_descends = !self
            .store
            .rebase_pending_of(session, &name)?
            .is_some_and(|p| {
                Some(p.rev) == consume
                    && matches!(
                        p.source,
                        strata_store::PendingSource::Publish | strata_store::PendingSource::Replay
                    )
            });
        self.move_inner(
            session,
            repo,
            new_base,
            head,
            consume,
            Some(baseline),
            None,
            require_descends,
        )
    }

    /// Agent moves keep G0/G2/G4, but check only dependency-directory
    /// holders. The caller snapshots with `walk_activity`, without a quiet window.
    pub fn move_workspace_agent(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
        consume: Option<u64>,
        baseline: &strata_store::MoveBaseline,
    ) -> Result<MoveReport> {
        let new = self.base_of(&new_base)?;
        let opts = RebaseOptions::for_move(&new, false)?;
        self.move_workspace_agent_resolving(
            session,
            repo,
            new_base,
            head,
            consume,
            baseline,
            &opts,
            &[],
        )
    }

    /// An Agent move with the report-bound, per-call resolution decisions.
    #[allow(clippy::too_many_arguments)]
    pub fn move_workspace_agent_resolving(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
        consume: Option<u64>,
        baseline: &strata_store::MoveBaseline,
        options: &RebaseOptions,
        kept: &[RepoPath],
    ) -> Result<MoveReport> {
        self.move_inner(
            session,
            repo,
            new_base,
            head,
            consume,
            Some(baseline),
            Some(AgentMove { options, kept }),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn move_inner(
        &self,
        session: &SessionId,
        repo: &RepoId,
        new_base: BaseGen,
        head: CommitOid,
        consume: Option<u64>,
        auto: Option<&strata_store::MoveBaseline>,
        agent: Option<AgentMove<'_>>,
        require_descends: bool,
    ) -> Result<MoveReport> {
        // ---- Phase A: checks; nothing is written.
        // 1.
        let name = self.repo_name(repo)?;
        // status-bar §11.2: the daemon's `move` activity, one per move, with
        // its phase (`checkpoint`, the intent's phases, then `old_tree`).
        let observed = crate::observe::begin(crate::observe::Work::Move {
            repo: name.clone(),
            session: session.clone(),
        });
        if new_base.repo != name {
            return Err(invalid(
                "repo_mismatch",
                format!("the new base is of repo {}, not {name}", new_base.repo),
                obj(
                    json!({ "repo_id": repo, "name": name.as_str(), "base_repo": new_base.repo.as_str() }),
                ),
            ));
        }
        let git = self.git(&name)?;
        let cfg = self.repo_cfg(&name)?;
        // 2.
        let rec = match self.store.session(session)? {
            Some(r) if r.lifecycle != Lifecycle::Removed => r,
            _ => return Err(no_such_session(session.as_str())),
        };
        match rec.lifecycle {
            Lifecycle::Active => {}
            Lifecycle::Unknown => {
                return Err(StrataError::new(
                    Code::Unknown,
                    format!("session {session} is Unknown; see git-strata status --session {session}"),
                )
                .with_detail(json!({
                    "reason": "session_unknown",
                    "session": session.as_str(),
                    "scene": rec.scene.clone().unwrap_or(Value::Null),
                })));
            }
            other => {
                let lc = format!("{other:?}").to_lowercase();
                return Err(invalid(
                    "lifecycle",
                    format!("session {session} is {lc}; a move needs an active session"),
                    obj(json!({ "session": session.as_str(), "lifecycle": lc })),
                ));
            }
        }
        // 3.
        let Some(ws) = rec.manifest.repos.get(&name) else {
            return Err(StrataError::not_in_session(session.as_str(), name.as_str()));
        };
        if !ws.tracked {
            return Err(invalid(
                "untracked_repo",
                format!("{name} is not tracked in session {session}; it never moves"),
                obj(json!({ "session": session.as_str(), "repo": name.as_str() })),
            ));
        }
        let row = rec.workspaces.get(&name).ok_or_else(|| {
            StrataError::new(
                Code::Corrupt,
                format!("session {session} has no workspace row for {name}"),
            )
            .with_detail(json!({ "session": session.as_str(), "repo": name.as_str() }))
        })?;
        if row.health == Health::Unknown {
            return Err(StrataError::new(
                Code::Unknown,
                format!("workspace {session}/{name} is Unknown; see git-strata status --session {session}"),
            )
            .with_detail(json!({
                "reason": "workspace_unknown",
                "session": session.as_str(),
                "repo": name.as_str(),
                "scene": row.scene.clone().unwrap_or(Value::Null),
            })));
        }
        if agent.is_some() {
            let open_move = self.store.move_intents(session)?.iter().any(|i| {
                i.repo == name && matches!(i.state, MoveState::Preparing | MoveState::Swapping)
            });
            let scene = rec.scene.is_some()
                || self
                    .store
                    .workspace_scene_live(session, &name, row.scene.is_some())?;
            if scene || open_move {
                return Err(auto_defer(
                    "state",
                    json!({"scene": scene, "open_move":open_move}),
                ));
            }
        }
        for p in [ws.path.clone(), ws.path.join(".git")] {
            if !exists(&p) {
                return Err(StrataError::new(
                    Code::NoSuchPath,
                    format!("{} is missing", p.display()),
                )
                .with_detail(
                    json!({ "path": p, "session": session.as_str(), "repo": name.as_str() }),
                ));
            }
        }
        let shadow_dir = self.shadow_dir(session, &name);
        let shadow = match git.shadow_at(&shadow_dir) {
            Ok(s) => s,
            Err(e) if e.code == Code::NoSuchPath => {
                return Err(StrataError::new(
                    Code::NoSuchPath,
                    format!("the shadow repository {} is missing", shadow_dir.display()),
                )
                .with_detail(json!({ "reason": "shadow_missing", "path": shadow_dir })));
            }
            Err(e) => return Err(e),
        };
        let root = rec.manifest.root.clone();
        let restore = root.join(format!("{}{name}", strata_overlay::RESTORE_TEMP_PREFIX));
        if non_empty_dir(&restore)? {
            return Err(StrataError::new(
                Code::Unknown,
                format!(
                    "an interrupted restore left {}; see git-strata status --session {session}",
                    restore.display()
                ),
            )
            .with_detail(json!({ "reason": "restore_scene", "path": restore })));
        }
        // 4.
        let old_gen = ws.base.clone();
        let from_head = ws.head.clone();
        if old_gen == new_base && from_head == head {
            return Ok(MoveReport {
                session: session.clone(),
                repo: name,
                from: old_gen,
                from_head,
                to: new_base,
                head,
                checkpoint: None,
                dropped: vec![],
                conflicts: row.conflicts.clone(),
                retained_generated: row.retained_generated.clone(),
                lww: vec![],
                uncarried: vec![],
                old_tree: None,
                warnings: Vec::new(),
            });
        }
        // New dependencies for the same tree are all a fork ever takes.
        if (&old_gen.tree, &from_head) != (&new_base.tree, &head) {
            self.store.refuse_fork(
                session,
                "it keeps the base it was made on, where it is compared with the others",
            )?;
        }
        // 5.
        let tree = git.tree_of(&head)?;
        if tree != new_base.tree {
            return Err(invalid(
                "head_tree",
                format!(
                    "{head} has tree {tree}, not the new base's {}",
                    new_base.tree
                ),
                obj(
                    json!({ "head": head.as_str(), "tree": tree.as_str(), "base_tree": new_base.tree.as_str() }),
                ),
            ));
        }
        // 6. The caller holds the move lock; recheck the actual current head.
        if require_descends && !git.is_ancestor(&from_head, &head)? {
            return Err(StrataError::new(Code::Conflict, "dependency move would drop base commits")
                .with_detail(json!({"reason":"base_ahead","session":session,"repo":name,"head":from_head,"target":head})));
        }
        if git.merge_base(&from_head, &head)?.is_none() {
            return Err(StrataError::new(
                Code::NoMergeBase,
                format!("{from_head} and {head} have no common ancestor"),
            )
            .with_detail(json!({ "a": from_head.as_str(), "b": head.as_str() })));
        }
        // 7.
        let Some(new_set) = strata_deps::find_set(self.store, &name, &new_base.deps)? else {
            return Err(invalid(
                "deps_unsealed",
                format!("dependency set {} of {name} is not sealed", new_base.deps),
                obj(json!({ "deps": new_base.deps.as_str() })),
            ));
        };
        let Some(old_set) = strata_deps::find_set(self.store, &name, &old_gen.deps)? else {
            return Err(StrataError::new(
                Code::Corrupt,
                format!(
                    "the workspace's dependency set {} of {name} is missing",
                    old_gen.deps
                ),
            )
            .with_detail(json!({ "reason": "deps_set_missing", "deps": old_gen.deps.as_str() })));
        };
        if !self.store.has_base_gen(&new_base)? {
            return Err(invalid(
                "base_unbuilt",
                format!(
                    "base generation {}/{} of {name} is not built",
                    new_base.tree, new_base.deps
                ),
                obj(json!({ "base": new_base })),
            ));
        }
        // 8.
        let mut dset: BTreeSet<RepoPath> = BTreeSet::new();
        dset.extend(cfg.deps_dirs.iter().cloned());
        dset.extend(old_set.dirs.iter().cloned());
        dset.extend(new_set.dirs.iter().cloned());
        let d: Vec<RepoPath> = dset.into_iter().collect();
        let holders = held_dirs(&ws.path, &d, auto.is_none() || agent.is_some())?;
        if !holders.is_empty() {
            return Err(open_files_error(&ws.path, holders));
        }
        // 9.
        self.collect_stopped_moves(session, &name, &shadow_dir)?;

        // ---- Phase B: the bases.
        let old = self.base_of(&old_gen)?;
        let new = self.base_of(&new_base)?;

        // ---- Phase C: the BeforeRollout checkpoint.
        observed.step("checkpoint");
        let wsref = WorkspaceRef {
            session,
            repo: &name,
            root: &ws.path,
            config: cfg,
            git,
            store: self.store,
        };
        let cp = self
            .before
            .checkpoint(&wsref, &old, CheckpointReason::BeforeRollout)?
            .checkpoint;

        // rm-followups §1.4 G4: the real rebase, from the checkpoint, before
        // the intent; a conflict outside `rm.regenerable` defers (the
        // checkpoint stays, nothing else is written).
        let rebase = || -> Result<_> {
            let ignorecase = git.read_index(&ws.path)?.ignorecase;
            let mut opts = RebaseOptions::for_move(&new, ignorecase)?;
            if let Some(a) = agent {
                opts.resolutions = a.options.resolutions.clone();
            }
            let overlay = Overlay::from_checkpoint(&cp);
            let mut rebased = strata_overlay::rebase(&overlay, &old, &new, self.store, &opts)?;
            let patterns = self.regenerable(&name)?;
            let regen = crate::Regenerable::new(&patterns, cfg);
            let mut retained = Vec::new();
            let mut blocking = Vec::new();
            let retained_at = SystemTime::now();
            for path in &rebased.conflicts {
                if let Some(pattern) = overlay.get(path).and_then(|e| regen.matching_pattern(e)) {
                    retained.push(RetainedGenerated {
                        path: path.clone(),
                        pattern: pattern.to_owned(),
                        target: head.clone(),
                        retained_at,
                    });
                } else {
                    blocking.push(path);
                }
            }
            if auto.is_some() && !blocking.is_empty() {
                let detail = if agent.is_some() {
                    conflict_detail(blocking)
                } else {
                    crate::conflict_retry::detail(blocking, &overlay, &old, &new)
                };
                return Err(auto_defer("conflicts", detail));
            }
            // O7: a later move is not an acknowledgement. A fresh conflict
            // on the same path takes precedence over the previous decision.
            for path in &row.conflicts {
                if rebased.conflicts.contains(path)
                    || agent.is_some_and(|a| {
                        a.options.resolutions.contains_key(path) || a.kept.contains(path)
                    })
                {
                    continue;
                }
                if let Some(previous) = row.retained_generated.iter().find(|r| r.path == *path) {
                    retained.push(previous.clone());
                }
                rebased.conflicts.push(path.clone());
            }
            Ok((rebased, ignorecase, retained))
        };
        let pre = auto.map(|_| rebase()).transpose()?;

        // A move that gives way (`with_walk_stop`) does so here, between the
        // steps of its preparation and once more before the swap. From the
        // swap on it runs to its end.
        strata_apfs::check_walk_stop()?;

        // ---- Phase D: the intent and the staging.
        // 12.
        let live = self.live_move(session, &name);
        let sname = format!("{MOVE_STAGING_PREFIX}{name}-{}", random_hex(8));
        let staging = root.join(&sname);
        let started = SystemTime::now();
        let policy = if agent.is_some() {
            strata_store::MoveActivityPolicy::Agent
        } else {
            strata_store::MoveActivityPolicy::Auto
        };
        let n = self.store.begin_move_with_policy(
            session, &name, &new_base, &head, &staging, started, auto, policy,
        )?;
        let mv = Mv {
            session,
            name: &name,
            n,
            staging: staging.clone(),
            shadow_dir: shadow_dir.clone(),
        };

        // 13. prepare.
        let old_admin = shadow_dir
            .join("worktrees")
            .join(row.generation.to_string());
        let prepared = (|| -> Result<_> {
            observed.step("prepare");
            self.store.set_move_phase(session, &name, n, "prepare")?;
            let (rebased, ignorecase, retained) = match pre {
                Some(x) => x,
                None => rebase()?,
            };
            let mut history = if let Some(a) = agent {
                let resolved: Vec<_> = a
                    .options
                    .resolutions
                    .keys()
                    .filter(|p| !a.kept.contains(p))
                    .collect();
                let whole_file: Vec<_> = a
                    .options
                    .resolutions
                    .iter()
                    .filter(|(_, r)| matches!(r, strata_overlay::Resolution::WholeFile))
                    .map(|(p, _)| p)
                    .collect();
                json!({"resolved":resolved,"kept":a.kept,"whole_file":whole_file})
            } else {
                json!({})
            };
            if !retained.is_empty() {
                history["retained_generated"] = json!(retained);
            }
            if agent.is_some() || !retained.is_empty() {
                self.store
                    .record_sync_resolution(session, &name, n, &history)?;
            }
            self.seams.hit("move.prepare", Some(&name))?;
            strata_apfs::clone_tree_stoppable(
                &self.store.base_dir(&new_base),
                &root,
                &rp(sname.clone()),
            )?;
            strata_apfs::check_walk_stop()?;
            strata_overlay::project(self.store, &rebased.overlay, &staging)?;
            let tracked = git.tracked_paths(&ws.head)?;
            let grafts = crate::graft::candidates(cfg, &tracked, ignorecase);
            let out = self.carry(
                &ws.path,
                &staging,
                &old,
                &cp.entries,
                &d,
                cfg,
                grafts,
                ignorecase,
                &name,
            )?;
            // Review P1-14: what the carry took and when, next to the old
            // tree's admin dir, for later judgements of the kept old tree.
            let grafted = Grafted {
                left: out.grafts.clone(),
                ..Default::default()
            };
            write_carried(&old_admin, n, &out.carried, &grafted);
            strata_apfs::check_walk_stop()?;
            // As late as the index of the new tree allows: it is written next and
            // records these times.
            let renewed =
                crate::file_times::renew(&staging, &ws.path, &old.manifest, &new.manifest)?;
            git.attach_worktree(&shadow, n, &head, &staging, &ws.path)?;
            strata_apfs::full_fsync(&strata_apfs::open_rooted(&root, &rp(sname.clone()))?)?;
            strata_apfs::full_fsync(&strata_apfs::open_root(&root)?)?;
            Ok((rebased, retained, out, renewed, ignorecase))
        })();
        let (rebased, retained_generated, carry, renewed, ignorecase) = match prepared {
            Ok(x) => x,
            Err(e) => return Err(self.prepare_failed(&mv, "prepare", e)),
        };
        let p = Prepared {
            mv,
            cfg,
            git,
            ws: ws.path.clone(),
            root,
            sname,
            old_admin,
            old,
            from_head,
            to: new_base,
            head,
            entries: cp.entries,
            deps_dirs: d,
            ignorecase,
            conflicts: rebased.conflicts,
            uncarried: carry.uncarried.into_iter().collect(),
            carried: Some(carry.carried),
            grafts: carry.grafts,
            renewed,
            consume,
            started,
            baseline: auto,
            agent: agent.is_some(),
            _live: live,
        };
        self.recheck(&p, &observed)
            .and_then(|()| strata_apfs::check_walk_stop())
            .map_err(|e| self.prepare_failed(&p.mv, "recheck", e))?;
        let Swapped {
            old_tree,
            old_holders,
            left,
        } = self.swap_in(&p, &observed)?;
        let mut uncarried = p.uncarried;
        uncarried.extend(left);
        uncarried.sort();
        Ok(MoveReport {
            session: session.clone(),
            repo: name.clone(),
            from: old_gen,
            from_head: p.from_head,
            to: p.to,
            head: p.head,
            checkpoint: Some(cp.id),
            dropped: rebased.dropped,
            conflicts: p.conflicts,
            retained_generated,
            lww: rebased.lww,
            uncarried,
            warnings: crate::cwd::held_warnings(old_tree.as_deref(), &old_holders),
            old_tree,
        })
    }

    /// §5.7 step 9: take away what earlier moves of `repo` left behind. One
    /// that stopped in its swap waits for `recover`.
    pub(crate) fn collect_stopped_moves(
        &self,
        session: &SessionId,
        repo: &RepoName,
        shadow_dir: &Path,
    ) -> Result<()> {
        let intents: Vec<MoveIntent> = self
            .store
            .move_intents(session)?
            .into_iter()
            .filter(|i| i.repo == *repo)
            .collect();
        for i in &intents {
            if i.state == MoveState::Swapping {
                return Err(invalid(
                    "move_awaiting_recover",
                    format!(
                        "move {} of {session}/{repo} stopped in its swap; it waits for recover",
                        i.n
                    ),
                    obj(json!({ "n": i.n, "staging": i.staging })),
                ));
            }
        }
        for i in &intents {
            match i.state {
                MoveState::Preparing => {
                    self.collect_leftover(&i.staging, shadow_dir, i.n)?;
                    self.store.set_move_state(
                        session,
                        repo,
                        i.n,
                        MoveState::Preparing,
                        MoveState::Abandoned,
                        None,
                        SystemTime::now(),
                    )?;
                }
                MoveState::Abandoned if exists(&i.staging) => {
                    self.collect_leftover(&i.staging, shadow_dir, i.n)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// §5.7 step 14: nothing was written to the workspace since the baseline,
    /// and nothing holds what the swap replaces. The caller holds the repo's
    /// lock, and gives a refusal to `prepare_failed`.
    pub(crate) fn recheck(&self, p: &Prepared<'_>, observed: &Observed) -> Result<()> {
        let (ws, staging, d) = (&p.ws, &p.mv.staging, &p.deps_dirs);
        observed.step("recheck");
        self.store
            .set_move_phase(p.mv.session, p.mv.name, p.mv.n, "recheck")?;
        self.seams.hit("move.recheck", Some(p.mv.name))?;
        if let Some(b) = p.baseline {
            // G4 step 14, an early-out only: G2's walk again, then one
            // scan of the whole workspace and the staging.
            let changed = match crate::activity::changed_since(ws, b) {
                Ok(v) => v,
                Err(e) if crate::activity::stopped(&e) => return Err(e),
                Err(e) => vec![format!("(walk error: {})", e.message)],
            };
            if !changed.is_empty() {
                let shown: Vec<&String> = changed.iter().take(20).collect();
                return Err(auto_defer(
                    "changed_during_move",
                    json!({ "paths": shown, "count": changed.len() }),
                ));
            }
            if !p.agent {
                let mut h = strata_deps::open_files(ws)?;
                h.extend(strata_deps::open_files(staging)?);
                if h.is_empty() {
                    return Ok(());
                }
                let e = open_files_error(ws, h);
                return Err(auto_defer("open_files", e.detail.unwrap_or(Value::Null)));
            }
        }
        let mut h = held_dirs(ws, d, true)?;
        h.extend(held_dirs(staging, d, true)?);
        if !h.is_empty() {
            return Err(open_files_error(ws, h));
        }
        // Final Explicit/Agent cwd check, under the lock immediately before
        // making the intent Swapping. Any refusal still cleans up preparation.
        crate::cwd::check_holders(ws)
    }

    /// §5.7 steps 15 to 20: put the staging in place, and judge the tree it
    /// replaced. The caller holds the repo's lock and has just rechecked.
    pub(crate) fn swap_in(&self, p: &Prepared<'_>, observed: &Observed) -> Result<Swapped> {
        let Prepared {
            mv,
            cfg,
            git,
            ws,
            root,
            sname,
            old_admin,
            old,
            from_head,
            to: new_base,
            head,
            entries,
            deps_dirs: d,
            conflicts,
            uncarried,
            started,
            ..
        } = p;
        let Mv {
            session,
            name,
            staging,
            ..
        } = mv;
        let n = mv.n;
        // 15.
        match self.store.set_move_state(
            session,
            name,
            n,
            MoveState::Preparing,
            MoveState::Swapping,
            Some(conflicts),
            SystemTime::now(),
        ) {
            Ok(true) => {}
            Ok(false) => {
                let e = StrataError::new(
                    Code::Unknown,
                    format!("move {n} of {session}/{name} left Preparing meanwhile"),
                )
                .with_detail(json!({ "reason": "intent_changed", "n": n }));
                return Err(self.prepare_failed(mv, "recheck", e));
            }
            Err(e) => return Err(self.prepare_failed(mv, "recheck", e)),
        }

        // ---- Phase E: the swap.
        let mut phase = "swap";
        let mut grafted = Grafted::default();
        let swapped = (|| -> Result<()> {
            observed.step("swap");
            self.store.set_move_phase(session, name, n, "swap")?;
            self.seams.hit("move.swap", Some(name))?;
            strata_apfs::rename_rooted(
                root,
                &rp(sname.clone()),
                &rp(name.as_str()),
                RenameMode::Swap,
            )?;
            if !p.grafts.is_empty() {
                // First of all: a build that starts now looks for its cache.
                self.seams.hit("move.graft", Some(name))?;
                let m0_ns = p.baseline.map_or(i128::MAX, |b| b.m0_ns.into());
                grafted = crate::graft::graft(root, sname, name.as_str(), &p.grafts, m0_ns);
                if let Some(carried) = &p.carried {
                    write_carried(old_admin, n, carried, &grafted);
                }
            }
            strata_apfs::full_fsync(&strata_apfs::open_root(root)?)?;
            phase = "pin";
            observed.step("pin");
            self.store.set_move_phase(session, name, n, "pin")?;
            self.seams.hit("move.pin", Some(name))?;
            git.update_ref(&pin_ref(session), head, Some(from_head))?;
            phase = "record";
            observed.step("record");
            self.store.set_move_phase(session, name, n, "record")?;
            self.seams.hit("move.record", Some(name))?;
            self.store.finish_move_consuming(
                session,
                name,
                n,
                conflicts,
                SystemTime::now(),
                p.consume,
            )
        })();
        if let Err(e) = swapped {
            if is_stop(&e) {
                return Err(e);
            }
            let kept = vec![ws.clone(), staging.clone()];
            let mut extra = Map::new();
            extra.insert("repo".into(), json!(name.as_str()));
            extra.insert("n".into(), json!(n));
            let err = unknown_error(
                SceneOp::Move,
                session,
                Some(name),
                phase,
                cause_of(&e),
                &kept,
                extra,
            );
            let scene = Scene {
                op: SceneOp::Move,
                session: (*session).clone(),
                repo: Some((*name).clone()),
                phase: phase.to_string(),
                at: SystemTime::now(),
                kept,
                error: err.clone(),
            };
            if let Ok(v) = serde_json::to_value(&scene) {
                let _ = self.store.fail_move(session, name, n, &v, scene.at);
            }
            return Err(err);
        }
        // What stayed behind is nowhere else, so the old tree is kept. Recorded
        // before anyone judges that tree: after a crash a worker does, and it could
        // take the tree away.
        let holds_more = !uncarried.is_empty() || !grafted.left.is_empty();
        if holds_more {
            let _ = self.store.set_old_tree(session, name, n, staging);
        }

        // ---- Phase F: the old tree (now at S). Failures here only show in
        // `old_tree` and status.
        observed.step("old_tree");
        let mut old_holders = Vec::new();
        let old_tree = match self.seams.hit("move.old_tree", Some(name)) {
            Err(e) if is_stop(&e) => return Err(e),
            Err(_) => Some(staging.clone()),
            Ok(()) => {
                // A build that ran before the swap has seen the old files, but it can
                // have ended after the first stamp, and nothing has to show that.
                let _ = crate::file_times::touch(ws, &p.renewed);
                let held = match strata_deps::open_files(staging) {
                    Ok(holders) => {
                        old_holders = holders;
                        !old_holders.is_empty()
                    }
                    Err(_) => true,
                };
                // Review P1-14: the overlay entries, and every carried
                // ignored entry as the carry took it.
                // rm-followups §1.4 G4 Phase F: an `Auto` move's old tree is
                // also held to the activity baseline; a change (or a walk
                // error) keeps it for good, with the late-write notice.
                let mut unjudged = false;
                let late = match p.baseline {
                    None => false,
                    Some(b) => {
                        let v = match crate::activity::changed_since(staging, b) {
                            Ok(v) => grafted.others(staging, v),
                            Err(e) if crate::activity::stopped(&e) => {
                                unjudged = true;
                                Vec::new()
                            }
                            Err(e) => vec![format!("(walk error: {})", e.message)],
                        };
                        if !v.is_empty() {
                            let moved = MoveIntent {
                                session: (*session).clone(),
                                repo: (*name).clone(),
                                n,
                                to: new_base.clone(),
                                head: head.clone(),
                                staging: staging.clone(),
                                phase: None,
                                state: MoveState::Done,
                                conflicts: None,
                                old_tree: None,
                                started: *started,
                                ended: Some(SystemTime::now()),
                            };
                            self.late_notice(&moved, &v, "late_writes");
                        }
                        !v.is_empty()
                    }
                };
                let unchanged = !holds_more
                    && !unjudged
                    && !late
                    && self.tree_matches(session, name, cfg, staging, old, entries)
                    && untouched(
                        staging,
                        old,
                        entries,
                        d,
                        cfg,
                        p.ignorecase,
                        p.carried.as_ref(),
                        *started,
                    );
                unjudged |= strata_apfs::walk_stopped();
                if !held && unchanged && !unjudged {
                    let gone = self.store.retire_dir(staging).is_ok() && {
                        let _ = self.retire_present(old_admin);
                        true
                    };
                    if gone { None } else { Some(staging.clone()) }
                } else {
                    if !holds_more && !unjudged && !unchanged {
                        let _ = self.store.set_old_tree(session, name, n, staging);
                    }
                    Some(staging.clone())
                }
            }
        };
        // 20. earlier trees kept only because they were held (status-perf
        // A1; new-lock §15.5: inline, a foreground judgement).
        if let Ok(all) = self.store.move_intents(session) {
            for i in all.iter().filter(|i| i.repo == **name) {
                if i.n == n || i.state != MoveState::Done || i.old_tree.is_some() {
                    continue;
                }
                let _ = self.collect_old_tree(&all, i, cfg);
            }
        }
        // new-lock §3.3: only this repo's trees changed.
        self.forget_old_trees_of(session, name);
        // G4 item 4: every `Auto` tree still kept gets its next Q pass;
        // invalidating verdicts above preserves other repos' queued retries.
        self.queue_auto_trees(session);

        Ok(Swapped {
            old_tree,
            old_holders,
            left: grafted.left,
        })
    }

    /// A `Base` for a registered generation (§5.7 step 10).
    pub(crate) fn base_of(&self, g: &BaseGen) -> Result<Base> {
        let manifest = self.store.manifest(&g.repo, &g.tree)?.ok_or_else(|| {
            StrataError::new(
                Code::Corrupt,
                format!("base {}/{} of {} has no manifest", g.tree, g.deps, g.repo),
            )
            .with_detail(json!({ "reason": "manifest_missing", "base": g }))
        })?;
        Ok(Base {
            r#gen: g.clone(),
            manifest: Arc::new(manifest),
            dir: self.store.base_dir(g),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn carry(
        &self,
        ws: &Path,
        staging: &Path,
        old: &Base,
        entries: &[OverlayEntry],
        d: &[RepoPath],
        cfg: &RepoConfig,
        grafts: Vec<RepoPath>,
        fold: bool,
        name: &RepoName,
    ) -> Result<crate::carry::CarryOut> {
        let mut owned: Vec<&str> = old.manifest.entries.keys().map(|p| p.as_str()).collect();
        for e in entries {
            owned.push(e.path.as_str());
            if let strata_types::EntryKind::Renamed { from, .. } = &e.kind {
                owned.push(from.as_str());
            }
        }
        let c = Carry {
            ws,
            dst: staging,
            owned,
            deps_dirs: d.iter().map(|p| p.as_str()).collect(),
            nested: strata_deps::nested_seed_caches(cfg),
            grafts,
            fold,
        };
        c.run(&|| self.seams.hit("move.carry", Some(name)))
    }

    /// Whether the tree at `dir` still reads as `entries` against `base`.
    fn tree_matches(
        &self,
        session: &SessionId,
        name: &RepoName,
        cfg: &RepoConfig,
        dir: &Path,
        base: &Base,
        entries: &[OverlayEntry],
    ) -> bool {
        let Ok(git) = self.git(name) else {
            return false;
        };
        let wsref = WorkspaceRef {
            session,
            repo: name,
            root: dir,
            config: cfg,
            git,
            store: self.store,
        };
        match strata_overlay::reconcile_full(&wsref, base) {
            Ok(o) => sorted(o.entries) == sorted(entries.to_vec()),
            Err(_) => false,
        }
    }

    /// The BeforeRollout checkpoint of a done move: the latest checkpoint of
    /// the workspace at or before the move started (§5.5 step 2.9).
    pub(crate) fn rollout_checkpoint(
        &self,
        i: &MoveIntent,
    ) -> Result<Option<strata_types::Checkpoint>> {
        let infos = self.store.checkpoints(&i.session, Some(&i.repo))?;
        let Some(info) = infos
            .iter()
            .filter(|c| c.at <= i.started)
            .max_by_key(|c| (c.at, c.id))
        else {
            return Ok(None);
        };
        Ok(Some(self.store.checkpoint(&i.session, info.id)?))
    }

    /// Whether a done move's old tree still matches its BeforeRollout
    /// checkpoint, and (review P1-14) still holds every carried ignored
    /// entry as the carry took it: judged against the record the move left
    /// in the old tree's admin dir, or, without one, against the move's
    /// start.
    pub(crate) fn old_tree_unchanged(&self, i: &MoveIntent, cfg: &RepoConfig) -> Result<bool> {
        // rm-followups §1.4 G4 item 5: an `Auto` move's tree is also held to
        // its persisted activity baseline (one shared rule).
        if matches!(
            self.auto_check(i, &crate::old_tree::old_path(i)),
            crate::old_tree::AutoCheck::Late | crate::old_tree::AutoCheck::Skipped
        ) {
            return Ok(false);
        }
        self.old_tree_matches(i, cfg)
    }

    /// [`Sessions::old_tree_unchanged`] without the activity baseline.
    pub(crate) fn old_tree_matches(&self, i: &MoveIntent, cfg: &RepoConfig) -> Result<bool> {
        let path = i.old_tree.clone().unwrap_or_else(|| i.staging.clone());
        let Some(cp) = self.rollout_checkpoint(i)? else {
            return Ok(false);
        };
        let base = self.base_of(&cp.base)?;
        if !self.tree_matches(&i.session, &i.repo, cfg, &path, &base, &cp.entries) {
            return Ok(false);
        }
        let mut d = self.deps_dirs(&i.repo, cfg, &[&cp.base.deps, &i.to.deps])?;
        let fold = self
            .git(&i.repo)?
            .read_index(&path)
            .map(|x| x.ignorecase)
            .unwrap_or(false);
        let record = self.carry_record(i)?;
        d.extend(record.iter().flat_map(|r| r.grafted.left.iter().cloned()));
        let carried = record.map(|r| r.carried);
        Ok(untouched(
            &path,
            &base,
            &cp.entries,
            &d,
            cfg,
            fold,
            carried.as_ref(),
            i.started,
        ))
    }

    /// The record that done move `i` left in the admin dir of its old tree.
    fn carry_record(&self, i: &MoveIntent) -> Result<Option<CarriedRecord>> {
        let all = self.store.move_intents(&i.session)?;
        let admin = self
            .shadow_dir(&i.session, &i.repo)
            .join("worktrees")
            .join(prior_generation(&all, i).to_string());
        Ok(read_carried(&admin, i.n))
    }

    /// What done move `i` renamed out of its old tree. Nothing without a
    /// record, so that what is missing there counts as changed.
    pub(crate) fn grafted(&self, i: &MoveIntent) -> Grafted {
        let record = self.carry_record(i).ok().flatten();
        record.map(|r| r.grafted).unwrap_or_default()
    }

    /// Every directory that dependencies are in: the configured ones, and
    /// those of the sets `deps`.
    pub(crate) fn deps_dirs(
        &self,
        repo: &RepoName,
        cfg: &RepoConfig,
        deps: &[&DepsSetId],
    ) -> Result<Vec<RepoPath>> {
        let mut dirs: BTreeSet<RepoPath> = cfg.deps_dirs.iter().cloned().collect();
        for deps in deps {
            if let Some(set) = strata_deps::find_set(self.store, repo, deps)? {
                dirs.extend(set.dirs.iter().cloned());
            }
        }
        Ok(dirs.into_iter().collect())
    }

    /// Retire `p` unless it is already gone.
    pub(crate) fn retire_present(&self, p: &Path) -> Result<()> {
        if !exists(p) {
            return Ok(());
        }
        match self.store.retire_dir(p) {
            Ok(_) => Ok(()),
            Err(e) if e.code == Code::NoSuchPath => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Take a move's internal staging away: retire the staging and the
    /// admin dir `worktrees/<n>`; a non-directory there (or at `worktrees`)
    /// is quarantined, never followed. Returns the quarantine path, if any.
    pub(crate) fn collect_leftover(
        &self,
        staging: &Path,
        shadow_dir: &Path,
        n: u64,
    ) -> Result<Option<PathBuf>> {
        self.retire_present(staging)?;
        self.collect_admin(shadow_dir, n)
    }

    /// The admin-dir half of `collect_leftover`: retire `worktrees/<n>`,
    /// quarantining a non-directory there (or at `worktrees`).
    pub(crate) fn collect_admin(&self, shadow_dir: &Path, n: u64) -> Result<Option<PathBuf>> {
        let wt = shadow_dir.join("worktrees");
        match lstat(&wt)
            .map_err(|e| strata_apfs::classify_io_error(&e, strata_apfs::IoSide::Read, &wt))?
        {
            None => return Ok(None),
            Some(m) if !m.is_dir() => {
                return quarantine(shadow_dir, "worktrees", "worktrees").map(Some);
            }
            Some(_) => {}
        }
        let admin = wt.join(n.to_string());
        match lstat(&admin)
            .map_err(|e| strata_apfs::classify_io_error(&e, strata_apfs::IoSide::Read, &admin))?
        {
            None => Ok(None),
            Some(m) if m.is_dir() => self.retire_present(&admin).map(|_| None),
            Some(_) => quarantine(shadow_dir, &format!("worktrees/{n}"), &n.to_string()).map(Some),
        }
    }

    /// §5.7 "第 13 步的失败": a named code refuses the move (staging taken
    /// away, intent Refused); an Unknown, or a failed take-away, leaves the
    /// staging and the Preparing intent for a later collection.
    pub(crate) fn prepare_failed(&self, mv: &Mv<'_>, phase: &str, e: StrataError) -> StrataError {
        if is_stop(&e) {
            return e;
        }
        if e.code != Code::Unknown {
            match self.collect_leftover(&mv.staging, &mv.shadow_dir, mv.n) {
                Ok(q) => {
                    let mut e = e;
                    if let Some(q) = q {
                        set_detail(&mut e, "quarantined", json!(q));
                    }
                    let _ = self.store.set_move_state(
                        mv.session,
                        mv.name,
                        mv.n,
                        MoveState::Preparing,
                        MoveState::Refused,
                        None,
                        SystemTime::now(),
                    );
                    return e;
                }
                Err(re) => {
                    let mut extra = Map::new();
                    extra.insert("repo".into(), json!(mv.name.as_str()));
                    extra.insert("n".into(), json!(mv.n));
                    extra.insert("refused".into(), cause_of(&e));
                    return unknown_error(
                        SceneOp::Move,
                        mv.session,
                        Some(mv.name),
                        phase,
                        cause_of(&re),
                        &self.prepare_kept(mv),
                        extra,
                    );
                }
            }
        }
        let mut extra = Map::new();
        extra.insert("repo".into(), json!(mv.name.as_str()));
        extra.insert("n".into(), json!(mv.n));
        unknown_error(
            SceneOp::Move,
            mv.session,
            Some(mv.name),
            phase,
            cause_of(&e),
            &self.prepare_kept(mv),
            extra,
        )
    }

    /// `kept` of a prepare-time Unknown: the staging (the intent names it),
    /// plus `worktrees/<n>` if it was made.
    fn prepare_kept(&self, mv: &Mv<'_>) -> Vec<PathBuf> {
        let mut kept = vec![mv.staging.clone()];
        let admin = mv.shadow_dir.join("worktrees").join(mv.n.to_string());
        if exists(&admin) {
            kept.push(admin);
        }
        kept
    }
}

/// The generation a done move `i` replaced: the previous done move's n, or
/// 1 (the generation `new` attaches).
pub(crate) fn prior_generation(all: &[MoveIntent], i: &MoveIntent) -> u64 {
    all.iter()
        .filter(|x| x.repo == i.repo && x.state == MoveState::Done && x.n < i.n)
        .map(|x| x.n)
        .max()
        .unwrap_or(1)
}

/// Move a non-directory entry of the shadow repository into
/// `<shadow>/strata-quarantine/<stem>-<nonce>`: only the entry itself, never
/// followed; a failure is Unknown.
fn quarantine(shadow_dir: &Path, from: &str, stem: &str) -> Result<PathBuf> {
    let to = format!("strata-quarantine/{stem}-{}", random_hex(8));
    let r = (|| -> Result<()> {
        match strata_apfs::mkdir_rooted(shadow_dir, &rp("strata-quarantine"), 0o755, false) {
            Ok(()) => {}
            Err(e) if e.code == Code::Exists => {}
            Err(e) => return Err(e),
        }
        strata_apfs::rename_rooted(shadow_dir, &rp(from), &rp(to.clone()), RenameMode::Excl)
    })();
    match r {
        Ok(()) => Ok(shadow_dir.join(&to)),
        Err(e) => {
            let mut u = StrataError::new(
                Code::Unknown,
                format!("could not quarantine {}: {}", shadow_dir.join(from).display(), e.message),
            )
            .with_detail(
                json!({ "reason": "quarantine_failed", "path": shadow_dir.join(from), "cause": cause_of(&e) }),
            );
            u.code = Code::Unknown;
            Err(u)
        }
    }
}

/// The carry record's file in an old tree's admin dir (review P1-14).
const CARRIED_FILE: &str = "strata-carried.json";

#[derive(Serialize, Deserialize)]
struct CarriedRecord {
    n: u64,
    carried: Carried,
    #[serde(default)]
    grafted: Grafted,
}

/// Best effort: without the record, later judgements hold every ignored
/// entry to the move's start (stricter, never looser). The move writes it again
/// after the renames, and whatever ends that write leaves the earlier one.
fn write_carried(admin: &Path, n: u64, carried: &Carried, grafted: &Grafted) {
    if let Ok(body) = serde_json::to_vec(&CarriedRecord {
        n,
        carried: carried.clone(),
        grafted: grafted.clone(),
    }) {
        let new = admin.join(format!("{CARRIED_FILE}.new"));
        let _ = std::fs::write(&new, body)
            .and_then(|()| std::fs::rename(&new, admin.join(CARRIED_FILE)));
    }
}

fn read_carried(admin: &Path, n: u64) -> Option<CarriedRecord> {
    let body = std::fs::read(admin.join(CARRIED_FILE)).ok()?;
    let r: CarriedRecord = serde_json::from_slice(&body).ok()?;
    (r.n == n).then_some(r)
}

/// Review P1-14: no ignored entry of the old tree at `tree` holds content
/// the carry did not take (`Carry::touched`). An error reads as touched.
#[allow(clippy::too_many_arguments)]
fn untouched(
    tree: &Path,
    old: &Base,
    entries: &[OverlayEntry],
    d: &[RepoPath],
    cfg: &RepoConfig,
    fold: bool,
    carried: Option<&Carried>,
    since: SystemTime,
) -> bool {
    let mut owned: Vec<&str> = old.manifest.entries.keys().map(|p| p.as_str()).collect();
    for e in entries {
        owned.push(e.path.as_str());
        if let strata_types::EntryKind::Renamed { from, .. } = &e.kind {
            owned.push(from.as_str());
        }
    }
    let c = Carry {
        ws: tree,
        dst: tree,
        owned,
        deps_dirs: d.iter().map(|p| p.as_str()).collect(),
        nested: strata_deps::nested_seed_caches(cfg),
        grafts: Vec::new(),
        fold,
    };
    matches!(c.touched(carried, since), Ok(None))
}

fn sorted(mut v: Vec<OverlayEntry>) -> Vec<OverlayEntry> {
    v.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
    v
}

/// Open files under each existing `dir/<d>`.
pub(crate) fn held_dirs(dir: &Path, d: &[RepoPath], defer_cwd: bool) -> Result<Vec<OpenFile>> {
    let mut out = Vec::new();
    for p in d {
        let full = dir.join(p.as_str());
        if matches!(lstat(&full), Ok(Some(m)) if m.is_dir()) {
            out.extend(strata_deps::open_files(&full)?);
        }
    }
    // Explicit/Agent cwd holds (including those inside dependency dirs) are
    // judged by the final whole-workspace guard and its narrow overrides.
    // Descriptors and mappings remain unconditional dependency protections.
    if defer_cwd {
        out.retain(|h| h.hold != strata_deps::Hold::Cwd);
    }
    Ok(out)
}

/// `detail.reason` of an `Auto` move's deferral.
pub const AUTO_DEFERRED: &str = "auto_deferred";

/// Keep the existing display limit. A change beyond the first 20 paths
/// must still make the next conflict hand-back eligible.
pub fn conflict_detail<'a>(paths: impl IntoIterator<Item = &'a RepoPath>) -> Value {
    let paths: BTreeSet<_> = paths.into_iter().collect();
    let shown: Vec<_> = paths.iter().take(20).collect();
    let mut detail = json!({ "paths": shown, "count": paths.len() });
    if paths.len() > shown.len() {
        let mut hash = blake3::Hasher::new();
        for path in paths {
            let bytes = path.as_str().as_bytes();
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        detail["paths_hash"] = json!(hash.finalize().to_hex().as_str());
    }
    detail
}

fn auto_defer(reason: &str, detail: Value) -> StrataError {
    StrataError::new(Code::Busy, format!("auto-rebase deferred: {reason}")).with_detail(
        json!({ "reason": AUTO_DEFERRED, "defer": { "reason": reason, "detail": detail } }),
    )
}

/// The `(reason, detail)` of an `Auto` move's deferral, if `e` is one.
pub fn auto_deferral(e: &StrataError) -> Option<(String, Value)> {
    let d = e.detail.as_ref()?;
    if e.code != Code::Busy || d.get("reason")?.as_str()? != AUTO_DEFERRED {
        return None;
    }
    let reason = d["defer"]["reason"].as_str()?.to_string();
    Some((reason, d["defer"]["detail"].clone()))
}

pub(crate) fn open_files_error(ws: &Path, holders: Vec<OpenFile>) -> StrataError {
    let pids: BTreeSet<i32> = holders.iter().map(|h| h.pid).collect();
    StrataError::new(
        Code::OpenFiles,
        format!(
            "processes {} hold files in the dependency directories of {}",
            pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "),
            ws.display()
        ),
    )
    .with_detail(json!({ "path": ws, "holders": crate::activity::holders_json(ws, &holders, 20), "count":holders.len() }))
}
