//! Forks (session.md, "Forks"): a new session whose workspaces start where a
//! snapshot has those of another session, uncommitted work included.
//!
//! Everything comes from what the snapshot keeps: base generations, the
//! commits under its refs, and the parent's checkpoints in the store. The
//! parent's directories are never read. So every fork of one snapshot starts
//! from the same state, whatever the parent does meanwhile and also once it
//! is gone, and nothing git ignores in the parent (`.env`, caches, runtime
//! state) can reach a fork. Seed files and caches come from the main
//! checkout, as for `new`.
//!
//! The layout is `new`'s ([`Sessions::enroll_and_build`]). This file supplies
//! the state that goes on the clones and proves that it arrived.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::FileKind;
use strata_deps::RepoWriteLock;
use strata_overlay::{DEFAULT_DIRTY_CAPACITY, Overlay, Tracker, WorkspaceRef};
use strata_store::{
    ForkRecord, Lifecycle, MoveState, PendingSource, Store, WorkspaceRecord, no_such_snapshot,
};
use strata_types::{
    AgentName, CheckpointReason, Code, EntryKind, RepoName, RepoPath, SessionId, SessionManifest,
    Snapshot, SnapshotDeps, SnapshotId, StrataError, WorkspaceState,
};

use crate::merge::left_base;
use crate::new::Build;
use crate::scene::SceneOp;
use crate::seed::{SeedSource, ancestors};
use crate::{Result, Sessions, dispatch, ticket};

/// How many paths a refusal names.
const PATHS_MAX: usize = 20;

/// What a caller asks for.
#[derive(Clone, Debug)]
pub struct ForkAsk {
    pub snapshot: SnapshotId,
    pub ticket: Option<String>,
    pub agent: Option<AgentName>,
    pub no_seed_caches: bool,
}

/// A fork that is ready to work in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkReport {
    pub manifest: SessionManifest,
    pub fork: ForkRecord,
    /// What it was made from. Content the snapshot lists as `uncaptured` is
    /// not in the fork.
    pub snapshot: Snapshot,
    /// The sealed dependencies of each repo beside what the fork's workspace
    /// and this machine have now. `snapshot` says it for its own time.
    pub deps: BTreeMap<RepoName, SnapshotDeps>,
    /// Files that still wait for a merge in the parent: its move to the base
    /// it shares with the fork kept the parent's version of them, and main's
    /// changes are in neither.
    pub conflicts: BTreeMap<RepoName, Vec<RepoPath>>,
    /// Seed files and caches of the main checkout that were not copied,
    /// because the state the fork starts from has something in their place.
    pub seeds_skipped: BTreeMap<RepoName, Vec<RepoPath>>,
    pub parent: ParentNow,
}

/// What keeps a new fork from being merged into the session it was made from,
/// at once or before long. It can be compared all the same.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentNow {
    /// The session takes no work any more.
    pub closed: bool,
    /// Where it no longer stands on the base it shares with the fork.
    pub moved: Vec<RepoName>,
    /// Where it leaves that base once it moves to what it published itself.
    /// Only a move to a newer main waits for the fork.
    pub leaving: Vec<RepoName>,
}

impl Sessions<'_> {
    /// Create a session that starts from a snapshot: the same repos, each at
    /// the snapshot's commit and base, with the snapshot's changes. It gets
    /// pins, shadow repositories and port leases of its own.
    ///
    /// A failure after the first visible write is rolled back like that of
    /// `new` (D56). The caller holds no queue: the snapshot is protected by
    /// the fork's own row from the commit that creates it.
    pub fn fork(&self, ask: &ForkAsk) -> Result<ForkReport> {
        self.refuse_if_shut_down()?;
        if let Some(t) = &ask.ticket {
            ticket::validate(t)?;
        }
        let record = self.store.snapshot(&ask.snapshot)?;
        let record = record.ok_or_else(|| no_such_snapshot(&ask.snapshot))?;
        let from = record.startable(SystemTime::now())?;
        let members: BTreeSet<RepoName> = from.repos.keys().cloned().collect();
        let tracked = from.repos.iter().filter(|(_, r)| r.tracked);
        let tracked: BTreeSet<RepoName> = tracked.map(|(name, _)| name.clone()).collect();
        for repo in &members {
            self.repo_cfg(repo)?;
        }
        self.validate_members(&members, &tracked, ask.no_seed_caches)?;
        let id = self.fresh_session_id()?;
        let repos: Vec<RepoName> = members.into_iter().collect();
        self.locks.check_fence(&repos)?;
        let conflicts = self.unmerged(from)?;
        let observed = crate::observe::begin(crate::observe::Work::SessionCreate {
            repos: repos.clone(),
            session: Some(id.clone()),
        });

        observed.step("base");
        let planned = dispatch::each_repo(&repos, &|_| Ok(()), &|r| {
            let at = &from.repos[r];
            let base = self.ensure_base_for(r, &at.base.tree, &at.base.deps)?;
            let caches = at.tracked && !ask.no_seed_caches;
            let plan = self.plan_repo(r, &base, &at.base.tree, caches)?;
            let changes = match at.checkpoint {
                Some(cp) => {
                    let cp = self.store.checkpoint(&from.session, cp)?;
                    let changes = Overlay::from_checkpoint(&cp);
                    self.refuse_excluded(&ask.snapshot, r, &changes)?;
                    Some(changes)
                }
                None => None,
            };
            Ok(((base, plan), changes))
        })?;
        let (mut plans, mut changes) = (BTreeMap::new(), BTreeMap::new());
        for (repo, (plan, overlay)) in planned {
            plans.insert(repo.clone(), plan);
            changes.extend(overlay.map(|o| (repo, o)));
        }

        let root = self.config.paths.root.join("sessions").join(id.as_str());
        let workspaces = from.repos.iter().map(|(repo, at)| {
            let state = WorkspaceState {
                base: plans[repo].0.clone(),
                head: at.head.clone(),
                path: root.join(repo.as_str()),
                tracked: at.tracked,
            };
            (repo.clone(), state)
        });
        let manifest = SessionManifest {
            id: id.clone(),
            ticket: ask.ticket.clone(),
            agent: ask.agent.clone(),
            root: root.clone(),
            repos: workspaces.collect(),
        };
        let start = ForkStart {
            snapshot: from,
            changes,
            skipped: Mutex::default(),
            deps: Mutex::default(),
        };
        let build = Build {
            plans: &plans,
            no_seed_caches: ask.no_seed_caches,
            fork: Some(&start),
        };
        self.enroll_and_build(&manifest, &build, &observed)?;
        let fork = self.store.fork_of(&id)?;
        let fork = fork.ok_or_else(|| strata_store::not_a_fork(&id))?;
        Ok(ForkReport {
            parent: self.parent_now(&fork)?,
            fork,
            manifest,
            snapshot: from.clone(),
            deps: start.deps.into_inner().unwrap_or_else(|p| p.into_inner()),
            conflicts,
            seeds_skipped: start
                .skipped
                .into_inner()
                .unwrap_or_else(|p| p.into_inner()),
        })
    }

    /// No checkpoint can hold a path that the configuration has excluded
    /// since the snapshot, so a fork's start could not be proved.
    fn refuse_excluded(
        &self,
        snapshot: &SnapshotId,
        repo: &RepoName,
        changes: &Overlay,
    ) -> Result<()> {
        let root = &self.config.paths.root;
        let states = changes.states();
        let paths = states.keys().copied();
        let paths = strata_overlay::excluded_paths(self.repo_cfg(repo)?, root, paths);
        if paths.is_empty() {
            return Ok(());
        }
        let message = format!(
            "snapshot {snapshot} has {} changed paths of {repo} that its deps_dirs or seed_caches cover by now; take a new snapshot",
            paths.len()
        );
        Err(
            StrataError::new(Code::InvalidInput, message).with_detail(json!({
                "reason": "snapshot_config",
                "repo": repo,
                "snapshot": snapshot,
                "count": paths.len(),
                "paths": &paths[..paths.len().min(PATHS_MAX)],
            })),
        )
    }

    /// The parent's unmerged files in the workspaces `from` was taken of. A
    /// repo it has moved since says nothing about them any more.
    fn unmerged(&self, from: &Snapshot) -> Result<BTreeMap<RepoName, Vec<RepoPath>>> {
        let Some(parent) = self.store.session(&from.session)? else {
            return Ok(BTreeMap::new());
        };
        let same = |repo: &RepoName, w: &WorkspaceRecord| {
            from.repos.get(repo).map(|r| r.generation) == Some(w.generation)
        };
        let rows = parent.workspaces.into_iter();
        let rows = rows.filter(|(repo, w)| !w.conflicts.is_empty() && same(repo, w));
        Ok(rows.map(|(repo, w)| (repo, w.conflicts)).collect())
    }

    /// The parent of `fork`, once the fork keeps it from following main.
    fn parent_now(&self, fork: &ForkRecord) -> Result<ParentNow> {
        let parent = self.store.session(&fork.parent)?;
        let Some(parent) = parent.filter(|p| p.lifecycle == Lifecycle::Active) else {
            return Ok(ParentNow {
                closed: true,
                ..ParentNow::default()
            });
        };
        let left = left_base(fork, &parent).into_keys().cloned();
        // A swap that has begun is not stopped by the fork any more.
        let swaps = self.store.move_intents(&fork.parent)?.into_iter();
        let swaps = swaps.filter(|i| {
            let at = fork.repos.get(&i.repo).filter(|at| at.tracked);
            i.state == MoveState::Swapping
                && at.is_some_and(|at| (&i.to.tree, &i.head) != (&at.base.tree, &at.head))
        });
        let moved: BTreeSet<RepoName> = left.chain(swaps.map(|i| i.repo)).collect();
        let due = self.store.rebase_pending(Some(&fork.parent))?.into_iter();
        let due = due.filter(|row| {
            let tracked = fork.repos.get(&row.repo).is_some_and(|at| at.tracked);
            // A publish or a replay under way takes over a row that waits.
            let planned = row.planned_publish.is_some() || row.planned_head.is_some();
            let waits = row.source == PendingSource::Main && !planned;
            tracked && !waits && !moved.contains(&row.repo)
        });
        Ok(ParentNow {
            closed: false,
            leaving: due.map(|row| row.repo).collect(),
            moved: moved.into_iter().collect(),
        })
    }

    /// What a session still `Creating` was being made by.
    pub(crate) fn creating_op(&self, id: &SessionId) -> SceneOp {
        match self.store.fork_of(id) {
            Ok(Some(_)) => SceneOp::Fork,
            _ => SceneOp::New,
        }
    }
}

/// The state a fork starts from, for the layout that is being built.
pub(crate) struct ForkStart<'a> {
    pub(crate) snapshot: &'a Snapshot,
    /// The parent's changes, for each tracked repo.
    changes: BTreeMap<RepoName, Overlay>,
    skipped: Mutex<BTreeMap<RepoName, Vec<RepoPath>>>,
    deps: Mutex<BTreeMap<RepoName, SnapshotDeps>>,
}

impl ForkStart<'_> {
    /// Put the parent's changes on `ws`, which is a whole clone of the base.
    pub(crate) fn place(&self, store: &Store, repo: &RepoName, ws: &Path) -> Result<()> {
        match self.changes.get(repo) {
            Some(o) if !o.is_empty() => strata_overlay::project(store, o, ws),
            _ => Ok(()),
        }
    }

    /// Whether the main checkout's seed at `path` fits into `ws`. The parent
    /// may have a file of its own there, and that one stays.
    pub(crate) fn takes(&self, repo: &RepoName, ws: &Path, path: &RepoPath) -> Result<bool> {
        let free = vacant(ws, path)?;
        if !free {
            let mut skipped = self.skipped.lock().unwrap_or_else(|p| p.into_inner());
            skipped.entry(repo.clone()).or_default().push(path.clone());
        }
        Ok(free)
    }

    /// The planned seed files that fit into `ws`.
    pub(crate) fn seeds(
        &self,
        repo: &RepoName,
        ws: &Path,
        plan: &[SeedSource],
    ) -> Result<Vec<SeedSource>> {
        let mut out = Vec::new();
        for seed in plan {
            if self.takes(repo, ws, &seed.path)? {
                out.push(seed.clone());
            }
        }
        Ok(out)
    }

    /// What the finished workspace of `repo` starts with: its changes, proved
    /// and recorded, and how its dependencies compare with the sealed ones.
    pub(crate) fn record(
        &self,
        s: &Sessions<'_>,
        m: &SessionManifest,
        repo: &RepoName,
    ) -> Result<()> {
        if let Some(want) = self.changes.get(repo) {
            self.record_changes(s, m, repo, want)?;
        }
        let found = strata_deps::facts_of(&s.deps_ctx(repo)?, &m.repos[repo].path)?;
        let sealed = self.snapshot.repos[repo].deps.sealed.clone();
        let mut deps = self.deps.lock().unwrap_or_else(|p| p.into_inner());
        deps.insert(repo.clone(), SnapshotDeps { sealed, found });
        Ok(())
    }

    /// The fork's own checkpoint of the state it starts from. It is what a
    /// later compare and merge measure from, so it is written only when the
    /// finished workspace holds exactly the parent's changes.
    fn record_changes(
        &self,
        s: &Sessions<'_>,
        m: &SessionManifest,
        repo: &RepoName,
        want: &Overlay,
    ) -> Result<()> {
        let ws = &m.repos[repo];
        let (git, base) = (s.git(repo)?, s.base_of(&ws.base)?);
        let at = WorkspaceRef {
            session: &m.id,
            repo,
            root: &ws.path,
            config: s.repo_cfg(repo)?,
            git,
            store: s.store,
        };
        // A new index knows only the commit. What the parent staged beyond it
        // may be ignored, and then git and strata see it only in the index.
        let staged = want.entries.iter();
        let staged = staged.filter(|e| matches!(e.kind, EntryKind::Added { .. }));
        let staged: Vec<RepoPath> = staged.map(|e| e.path.clone()).collect();
        git.track(&ws.path, &staged)?;
        // The exclude files outside the repo may have changed since the
        // snapshot and now hide what was plainly untracked in the parent.
        let mut tracker = Tracker::new(&ws.path, DEFAULT_DIRTY_CAPACITY);
        let seen = strata_overlay::compute(&at, &base, &mut tracker, None)?.overlay;
        let shown = seen.states();
        let hidden = want.states().into_iter();
        let hidden = hidden.filter(|(p, state)| state.is_some() && !shown.contains_key(p));
        let hidden: Vec<RepoPath> = hidden.map(|(p, _)| p.clone()).collect();
        git.track(&ws.path, &hidden)?;

        let reason = CheckpointReason::snapshot(&self.snapshot.id);
        let cp = strata_overlay::checkpoint(&at, &base, Some(&mut tracker), reason)?.checkpoint;
        self.verify(repo, want, &Overlay::from_checkpoint(&cp))?;
        s.store.set_fork_checkpoint(&m.id, repo, cp.id)
    }

    fn verify(&self, repo: &RepoName, want: &Overlay, got: &Overlay) -> Result<()> {
        let differ = want.differs_from(got);
        if differ.is_empty() {
            return Ok(());
        }
        let snapshot = &self.snapshot.id;
        let message = format!(
            "the new workspace of {repo} does not hold what snapshot {snapshot} has ({} paths differ)",
            differ.len()
        );
        Err(StrataError::new(Code::Corrupt, message).with_detail(json!({
            "reason": "fork_state",
            "repo": repo,
            "snapshot": snapshot,
            "count": differ.len(),
            "paths": &differ[..differ.len().min(PATHS_MAX)],
        })))
    }
}

/// Whether something can be created at `path` in `dir`: nothing is there,
/// and only real directories lead to it.
pub(crate) fn vacant(dir: &Path, path: &RepoPath) -> Result<bool> {
    for parent in ancestors(path) {
        match strata_apfs::attrs_of(dir, &parent) {
            Ok(at) if matches!(at.kind, FileKind::Dir) => {}
            Err(e) if e.code == Code::NoSuchPath => return Ok(true),
            Err(e) if e.code != Code::NotDirectory => return Err(e),
            _ => return Ok(false),
        }
    }
    match strata_apfs::attrs_of(dir, path) {
        Err(e) if e.code == Code::NoSuchPath => Ok(true),
        Err(e) if e.code != Code::NotDirectory => Err(e),
        _ => Ok(false),
    }
}
