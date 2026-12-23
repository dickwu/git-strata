//! main-sync §5: local history cached off the request path; store-only
//! metadata and a conservative live Tracker verdict are joined at read time.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::time::SystemTime;

use strata_deps::{ProposalOrigin, ProposalState};
use strata_gitio::CommitSummary;
use strata_store::{Health, Lifecycle, MoveState, RebasePending, SessionRecord};
use strata_types::{
    BaseGen, Code, CommitOid, RepoName, RepoPath, RepoUpstream, SessionId, StrataError, SyncDeps,
    Upstream, UpstreamAuto, UpstreamCommit, UpstreamDeps, UpstreamMain, WorkspaceState,
};

use crate::Result;
use crate::startup::Core;

mod edits;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Full,
    Cached,
}

/// Last completed Tracker scan's install-input identity. Missing state
/// cannot prove a clean workspace; status itself never fills it by walking.
pub struct Live {
    pub unpublished: bool,
    pub inputs: Option<(String, String)>, // (workspace inputs, base-tree inputs)
}
impl Default for Live {
    fn default() -> Self {
        Self {
            unpublished: true,
            inputs: None,
        }
    }
}

type Key = (
    RepoName,
    CommitOid,
    Option<CommitOid>,
    Option<CommitOid>,
    String,
);
type DepsKey = (SessionId, BaseGen, u64, strata_types::ProposalId, String);
#[derive(Clone)]
struct Graph {
    main: Option<UpstreamMain>,
    behind: u32,
    ahead: u32,
    capped: bool,
    diverged: bool,
    base_only: Vec<CommitOid>,
    commits: Vec<CommitSummary>,
}

/// Retargeting may preserve both first_at and the previous attempt count.
#[derive(PartialEq, Eq)]
struct BlockingConflict {
    target: Option<String>,
    paths: BTreeSet<String>,
    count: u64,
    paths_hash: Option<String>,
}

impl BlockingConflict {
    fn of(p: &RebasePending) -> Self {
        let detail = p.detail.as_ref().unwrap_or(&serde_json::Value::Null);
        let paths: BTreeSet<_> = detail["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        Self {
            target: p.head.clone(),
            count: detail["count"].as_u64().unwrap_or(paths.len() as u64),
            paths,
            paths_hash: detail["paths_hash"].as_str().map(str::to_owned),
        }
    }
}

#[derive(Default)]
struct Escalations {
    // An intervening quiet-window deferral does not clear an earlier conflict.
    activity: Option<(SystemTime, String)>,
    blocked: Option<(BlockingConflict, String)>,
    stored: Option<(CommitOid, BTreeSet<RepoPath>)>,
    edits: Option<edits::Notice>,
}

impl Escalations {
    fn pending_at(&self, p: &RebasePending) -> Option<String> {
        if p.reason == "conflicts" {
            let (seen, at) = self.blocked.as_ref()?;
            return (*seen == BlockingConflict::of(p)).then(|| at.clone());
        }
        let (first, at) = self.activity.as_ref()?;
        (*first == p.first_at).then(|| at.clone())
    }

    fn check_pending(&mut self, p: &RebasePending, now: SystemTime) -> (String, bool) {
        if let Some(at) = self.pending_at(p) {
            return (at, false);
        }
        let at = timestamp(&now);
        if p.reason == "conflicts" {
            self.blocked = Some((BlockingConflict::of(p), at.clone()));
        } else {
            self.activity = Some((p.first_at, at.clone()));
        }
        (at, true)
    }

    fn check_stored(
        &mut self,
        core: &Core,
        id: &SessionId,
        repo: &RepoName,
        returned: &mut RepoUpstream,
    ) -> Result<()> {
        if returned.conflicts.is_empty() && self.stored.is_none() {
            return Ok(());
        }
        // An acknowledgement or move may have raced session(). A stale
        // empty snapshot must not reset a latch consumed by a newer hook.
        let row = core.store.session(id)?;
        let current = row.as_ref().filter(|r| r.lifecycle == Lifecycle::Active);
        let workspace = current.and_then(|r| r.workspaces.get(repo));
        if workspace.is_none_or(|w| w.conflicts.is_empty()) {
            self.stored = None;
        }
        if returned.conflicts.is_empty() {
            return Ok(());
        }
        let valid = current
            .and_then(|r| r.manifest.repos.get(repo))
            .is_some_and(|w| w.tracked && w.head == returned.base_head)
            && workspace
                .is_some_and(|w| w.health == Health::Ok && w.conflicts == returned.conflicts);
        let identity = (
            returned.base_head.clone(),
            returned.conflicts.iter().cloned().collect(),
        );
        let fresh = valid && self.stored.as_ref() != Some(&identity);
        if fresh {
            self.stored = Some(identity);
        }
        returned.conflicts_escalation_new = Some(fresh);
        Ok(())
    }
}

/// An unbound acknowledgement cannot mix in paths from a saved sync
/// report. Offer the legacy-only paths first, then the report's binding.
fn sync_fix(
    core: &Core,
    id: &SessionId,
    repo: &RepoName,
    conflicts: &[RepoPath],
) -> Result<String> {
    let report = if conflicts.is_empty() {
        Vec::new()
    } else {
        core.store.sync_report(id, repo)?
    };
    Ok(ack_command(id, repo, conflicts, &report))
}

/// The command that acknowledges `conflicts` of a workspace: bound to the
/// saved `report` when they are all in it, else the paths it does not have.
pub fn ack_command(
    id: &SessionId,
    repo: &RepoName,
    conflicts: &[RepoPath],
    report: &[strata_store::SyncReportRow],
) -> String {
    let command = |paths| strata_session::cwd::sync_command(id.as_str(), repo, paths);
    let Some(binding) = report.first() else {
        return command(conflicts);
    };
    let reported: BTreeSet<_> = report.iter().map(|r| &r.path).collect();
    let legacy: Vec<_> = conflicts
        .iter()
        .filter(|p| !reported.contains(p))
        .cloned()
        .collect();
    if !legacy.is_empty() {
        return command(&legacy);
    }
    format!(
        "{} --target {} --generation {}",
        command(conflicts),
        binding.target,
        binding.generation
    )
}

#[derive(Default)]
struct Entries {
    escalations: BTreeMap<(SessionId, RepoName), Escalations>,
    tips: BTreeMap<(RepoName, String), (Option<CommitOid>, Option<CommitOid>)>,
    graphs: VecDeque<(Key, Graph)>,
    deps: VecDeque<(DepsKey, String)>,
    edits: VecDeque<(edits::Key, edits::Snapshot)>,
}

#[derive(Default)]
pub struct Cache(
    Mutex<Entries>,
    #[cfg(feature = "test-seams")] std::sync::atomic::AtomicBool,
);
const CACHE_LIMIT: usize = 512;

impl Cache {
    #[cfg(feature = "test-seams")]
    pub fn fail_for_test(&self, fail: bool) {
        self.1.store(fail, std::sync::atomic::Ordering::Relaxed);
    }
    fn graph(
        &self,
        core: &Core,
        repo: &RepoName,
        ws: &WorkspaceState,
        mode: ReadMode,
    ) -> Result<Option<Graph>> {
        let (tip, b) = if mode == ReadMode::Full {
            let tip = strata_deps::main_tip(
                &core.snapshot()?.config.repos[repo],
                &core.snapshot()?.gits[repo],
            )?;
            let b = strata_publish::merge_base(
                &core.snapshot()?.gits[repo],
                &core.snapshot()?.config.repos[repo],
            )
            .ok();
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .tips
                .insert(
                    (repo.clone(), core.cfg_hash(repo)?),
                    (tip.clone(), b.clone()),
                );
            (tip, b)
        } else {
            let c = self.0.lock().unwrap_or_else(|p| p.into_inner());
            let Some(tip) = c.tips.get(&(repo.clone(), core.cfg_hash(repo)?)) else {
                return Ok(None);
            };
            tip.clone()
        };
        let key = (
            repo.clone(),
            ws.head.clone(),
            tip.clone(),
            b.clone(),
            core.cfg_hash(repo)?,
        );
        if let Some((_, g)) = self
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .graphs
            .iter()
            .find(|(k, _)| *k == key)
        {
            return Ok(Some(g.clone()));
        }
        if mode == ReadMode::Cached {
            return Ok(None);
        }
        let git = &core.snapshot()?.gits[repo];
        let mut graph = Graph {
            main: None,
            behind: 0,
            ahead: 0,
            capped: false,
            diverged: false,
            base_only: Vec::new(),
            commits: Vec::new(),
        };
        if let Some(tip) = tip {
            // Without B we can prove acceptance on main, but cannot decide
            // an ahead/diverged head. Do not report a guessed ahead count.
            if b.is_none() && !git.is_ancestor(&ws.head, &tip)? {
                return Ok(None);
            }
            graph.main = Some(UpstreamMain {
                tree: git.tree_of(&tip)?,
                head: tip.clone(),
            });
            let (base_only, more) =
                git.base_only(&ws.head, &tip, b.as_ref().unwrap_or(&tip), 1000)?;
            graph.ahead = base_only.len() as u32;
            graph.capped |= more;
            graph.base_only = base_only.into_iter().take(20).map(|(c, _)| c).collect();
            if !git.is_ancestor(&tip, &ws.head)? {
                let count = git.count_between(&ws.head, &tip, 1001)?;
                graph.behind = count.min(1000);
                graph.capped |= count > 1000;
                graph.diverged = !git.is_ancestor(&ws.head, &tip)?;
                graph.commits = git.history_between(&ws.head, &tip, 20)?;
            }
        }
        let mut c = self.0.lock().unwrap_or_else(|p| p.into_inner());
        c.graphs.retain(|(k, _)| *k != key);
        c.graphs.push_back((key, graph.clone()));
        while c.graphs.len() > CACHE_LIMIT {
            c.graphs.pop_front();
        }
        Ok(Some(graph))
    }

    /// Only a Stop-hook check consumes this latch. Status reads do not.
    pub fn hand_back(&self, core: &Core, id: &SessionId, upstream: &mut Upstream) -> Result<()> {
        self.hand_back_inner(core, id, upstream, || {})
    }

    #[cfg(feature = "test-seams")]
    pub fn hand_back_rechecking_for_test(
        &self,
        core: &Core,
        id: &SessionId,
        upstream: &mut Upstream,
        before_recheck: impl FnOnce(),
    ) -> Result<()> {
        self.hand_back_inner(core, id, upstream, before_recheck)
    }

    fn hand_back_inner(
        &self,
        core: &Core,
        id: &SessionId,
        upstream: &mut Upstream,
        before_recheck: impl FnOnce(),
    ) -> Result<()> {
        let now = SystemTime::now();
        let rows = core.store.rebase_pending(Some(id))?;
        let fixed = core.store.fixed_bases()?;
        before_recheck();
        for (repo, returned) in &mut upstream.repos {
            let snapshot = rows.iter().find(|p| &p.repo == repo);
            let (current, escalation) = {
                let mut cache = self.0.lock().unwrap_or_else(|p| p.into_inner());
                // Serialize latch checks across hooks and revalidate the revision
                // AND eligibility fields (deferral itself need not bump rev).
                let current = core.store.rebase_pending_of(id, repo)?;
                let key = (id.clone(), repo.clone());
                // Rejoin the current generation and target under the same
                // mutex as the latch. Never consume a superseded preview.
                let preview = if !returned.shared_paths.is_empty() {
                    core.store.session(id)?.as_ref().and_then(|row| {
                        if row.manifest.repos.get(repo)?.head != returned.base_head {
                            return None;
                        }
                        cache.preview(core, row, current.as_ref(), returned.main.as_ref())
                    })
                } else {
                    None
                };
                let latches = cache.escalations.entry(key.clone()).or_default();
                if current.is_none() {
                    latches.activity = None;
                    latches.blocked = None;
                    latches.edits = None;
                }
                if !returned.shared_paths.is_empty() {
                    edits::Snapshot::hand_back(preview, returned, &mut latches.edits);
                }
                latches.check_stored(core, id, repo, returned)?;
                let escalation = current
                    .as_ref()
                    .filter(|p| {
                        snapshot == Some(*p)
                            && !fixed.holds(p)
                            && strata_session::rebase_stuck(p, now)
                    })
                    .map(|p| latches.check_pending(p, now));
                if latches.activity.is_none()
                    && latches.blocked.is_none()
                    && latches.stored.is_none()
                    && latches.edits.is_none()
                {
                    cache.escalations.remove(&key);
                }
                (current, escalation)
            };
            returned.auto = current
                .as_ref()
                .map(|p| self.auto_snapshot(p, fixed.holds(p), now))
                .transpose()?;
            if let Some((at, fresh)) = escalation {
                let auto = returned
                    .auto
                    .as_mut()
                    .expect("eligible current row was rendered");
                auto.escalated_at = Some(at);
                auto.escalation_new = fresh;
            }
            if current.as_ref().is_some_and(|p| p.reason == "conflicts") {
                // Signal a conflict-aware hook even on a lost recheck. Older
                // daemons had neither latch for conflicts.
                returned.conflicts_escalation_new.get_or_insert(false);
            }
        }
        upstream.clean = is_clean(&upstream.repos);
        Ok(())
    }

    /// `held`: the row waits for the forks of its session. Then nothing is
    /// stuck, and what stopped its last attempt says nothing about it now.
    fn auto_snapshot(
        &self,
        p: &strata_store::RebasePending,
        held: bool,
        now: std::time::SystemTime,
    ) -> Result<UpstreamAuto> {
        let escalated_at = if !held && strata_session::rebase_stuck(p, now) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .escalations
                .get(&(p.session.clone(), p.repo.clone()))
                .and_then(|latches| latches.pending_at(p))
        } else {
            None
        };
        Ok(UpstreamAuto {
            escalated_at,
            escalation_new: false,
            source: match p.source {
                strata_store::PendingSource::Main => "main",
                strata_store::PendingSource::Replay => "replay",
                strata_store::PendingSource::Publish => "publish",
            }
            .into(),
            state: if held
                || p.head.is_none()
                || p.unpushed
                || matches!(
                    p.reason.as_str(),
                    "installing" | "waiting_install" | "needs_push" | "publish_unfinished"
                ) {
                "waiting"
            } else if p.attempts > 0 {
                "deferred"
            } else {
                "pending"
            }
            .into(),
            reason: Some(if held {
                strata_session::HELD_BY_FORKS.into()
            } else {
                p.reason.clone()
            }),
            since: timestamp(&p.first_at),
            attempts: p.attempts,
            target: match (&p.head, &p.tree) {
                (Some(head), Some(tree)) => Some(UpstreamMain {
                    head: CommitOid::try_from(head.clone())?,
                    tree: strata_types::TreeOid::try_from(tree.clone())?,
                }),
                _ => None,
            },
            detail: p
                .detail
                .as_ref()
                .filter(|_| !held)
                .map(strata_session::conflict_retry::public_detail),
        })
    }

    /// No Git, filesystem walk, or store write. A changed base without a
    /// warmed entry is explicitly unchecked rather than reported as zero.
    pub fn behind(
        &self,
        core: &Core,
        row: &SessionRecord,
    ) -> BTreeMap<RepoName, strata_session::BehindStatus> {
        row.manifest
            .repos
            .iter()
            .filter(|(repo, w)| {
                w.tracked
                    && row
                        .workspaces
                        .get(*repo)
                        .is_some_and(|r| r.health == Health::Ok)
            })
            .map(|(repo, ws)| {
                let g = self.graph(core, repo, ws, ReadMode::Cached).ok().flatten();
                (
                    repo.clone(),
                    strata_session::BehindStatus {
                        behind: g.as_ref().map(|g| g.behind),
                        unchecked: g.is_none(),
                    },
                )
            })
            .collect()
    }

    pub fn session(
        &self,
        core: &Core,
        row: &SessionRecord,
        mode: ReadMode,
        mut live: impl FnMut(&RepoName, &WorkspaceState, u64) -> Live,
    ) -> Result<Upstream> {
        let _catalog = core.admit();
        #[cfg(feature = "test-seams")]
        if self.1.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(StrataError::new(
                Code::Unknown,
                "injected upstream enrichment failure",
            ));
        }
        let mut repos = BTreeMap::new();
        let mut fetched = Vec::new();
        let mut moves = None;
        let bases = core.store.fixed_bases()?;
        let is_fork = bases.is_fork(&row.manifest.id);
        let is_fixed = bases.is_fixed(&row.manifest.id);
        for (repo, ws) in &row.manifest.repos {
            let Some(rec) = row.workspaces.get(repo).filter(|r| r.health == Health::Ok) else {
                continue;
            };
            if core
                .store
                .workspace_scene_live(&row.manifest.id, repo, rec.scene.is_some())?
            {
                continue;
            }
            if !ws.tracked {
                continue;
            }
            let Some(cfg) = core.snapshot()?.config.repos.get(repo) else {
                return Err(StrataError::new(
                    Code::NoSuchRepo,
                    format!("no repo named {repo}"),
                ));
            };
            let graph = self.graph(core, repo, ws, mode)?;
            let live = live(repo, ws, rec.generation);
            // A proposal moves its sessions to main's tree, and a fork never
            // leaves its own.
            let deps = if is_fork {
                None
            } else {
                self.deps(
                    core,
                    row,
                    repo,
                    ws,
                    rec.generation,
                    mode,
                    live.inputs.as_ref(),
                )?
            };
            let following = cfg.follow_main() && !is_fixed;
            let held_by_forks = cfg.follow_main() && is_fixed && !is_fork;
            let pending = core.store.rebase_pending_of(&row.manifest.id, repo)?;
            // What the session published itself still moves it. When that move
            // is stuck a sync helps; any other sync would only take the session
            // away from the base of its forks.
            let owed = pending
                .as_ref()
                .is_some_and(|p| p.head.is_some() && !bases.holds(p));
            let auto = pending
                .as_ref()
                .map(|p| self.auto_snapshot(p, bases.holds(p), std::time::SystemTime::now()))
                .transpose()?;
            let (conflicts_since, conflicts_regenerable) = if rec.conflicts.is_empty() {
                (None, None)
            } else {
                if moves.is_none() {
                    moves = Some(core.store.move_intents(&row.manifest.id)?);
                }
                let since = moves
                    .iter()
                    .flatten()
                    .find(|m| {
                        m.repo == *repo && m.n == rec.generation && m.state == MoveState::Done
                    })
                    .and_then(|m| m.ended.as_ref())
                    .map(timestamp);
                let rules = strata_session::Regenerable::new(&core.pinned(repo)?.regenerable, cfg);
                (
                    since,
                    Some(rec.conflicts.iter().all(|path| rules.matches_path(path))),
                )
            };
            fetched.push(core.store.repo_fetch(repo)?.and_then(|f| f.ok_at));
            let main = graph.as_ref().and_then(|g| g.main.clone());
            let preview = if following && live.unpublished && pending.is_some() {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .preview(core, row, pending.as_ref(), main.as_ref())
                    .unwrap_or_default()
            } else {
                edits::Snapshot::default()
            };
            repos.insert(
                repo.clone(),
                RepoUpstream {
                    ahead: graph.as_ref().map_or(0, |g| g.ahead),
                    following,
                    held_by_forks,
                    behind: graph.as_ref().map(|g| g.behind),
                    capped: graph.as_ref().is_some_and(|g| g.capped),
                    unchecked: graph.is_none(),
                    diverged: graph.as_ref().is_some_and(|g| g.diverged),
                    base_only: graph
                        .as_ref()
                        .map(|g| g.base_only.clone())
                        .unwrap_or_default(),
                    main,
                    base_head: ws.head.clone(),
                    commits: if mode == ReadMode::Full {
                        graph
                            .as_ref()
                            .map(|g| {
                                g.commits
                                    .iter()
                                    .map(|c| UpstreamCommit {
                                        oid: c.oid.clone(),
                                        subject: c.subject.clone(),
                                        author: c.author.clone(),
                                        own: c
                                            .sessions
                                            .iter()
                                            .any(|s| s == row.manifest.id.as_str()),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    },
                    deps,
                    auto,
                    conflicts: rec.conflicts.clone(),
                    retained_generated: rec.retained_generated.clone(),
                    conflicts_since,
                    conflicts_regenerable,
                    conflicts_escalation_new: None,
                    shared_paths: preview.shared,
                    shared_count: preview.shared_count,
                    overlap_paths: preview.overlaps,
                    overlap_count: preview.overlap_count,
                    overlap_escalation_new: None,
                    unpublished: Some(live.unpublished),
                    fix: (following || (held_by_forks && owed))
                        .then(|| sync_fix(core, &row.manifest.id, repo, &rec.conflicts))
                        .transpose()?,
                },
            );
        }
        let as_of = if fetched.iter().all(Option::is_some) {
            fetched.into_iter().flatten().min().map(|t| timestamp(&t))
        } else {
            None
        };
        Ok(Upstream {
            as_of_rm: None,
            as_of,
            clean: is_clean(&repos),
            repos,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn deps(
        &self,
        core: &Core,
        row: &SessionRecord,
        repo: &RepoName,
        ws: &WorkspaceState,
        generation: u64,
        mode: ReadMode,
        inputs: Option<&(String, String)>,
    ) -> Result<Option<UpstreamDeps>> {
        let open = strata_deps::open_proposals(&core.store, Some(repo))?;
        let Some(p) = open
            .iter()
            .find(|p| p.state == ProposalState::Pending && p.to != ws.base.deps)
        else {
            return Ok(None);
        };
        let key = (
            row.manifest.id.clone(),
            ws.base.clone(),
            generation,
            p.id,
            core.cfg_hash(repo)?,
        );
        let summary = if mode == ReadMode::Full
            && let Some(pass) = core.drain.background("deps_summary")
        {
            let cfg = &core.snapshot()?.config.repos[repo];
            let git = &core.snapshot()?.gits[repo];
            let summary = p.head.as_ref().and_then(|head| {
                match strata_deps::changes_with_guard(git, cfg, &ws.head, head, pass) {
                    Ok(c) => Some(c.summary),
                    Err(e) => {
                        tracing::debug!(%repo, error = %e, "upstream deps summary omitted");
                        None
                    }
                }
            });
            let mut c = self.0.lock().unwrap_or_else(|p| p.into_inner());
            // A transient busy/error/timeout keeps the last good value for this
            // exact key. Other generations/proposals cannot reuse that value;
            // their old entries age out under the existing cache bound.
            if let Some(summary) = summary {
                c.deps.retain(|(k, _)| *k != key);
                c.deps.push_back((key.clone(), summary));
            }
            while c.deps.len() > CACHE_LIMIT {
                c.deps.pop_front();
            }
            c.deps
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, s)| s.clone())
        } else {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .deps
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, x)| x.clone())
        };
        // Rollout's input comparisons, using a completed live scan rather
        // than hashing the workspace on a status/check/hook request.
        let mut local_state = None;
        if let Some((found, base_inputs)) = inputs
            && found != &p.to_inputs
        {
            if found != base_inputs
                && open.iter().any(|q| {
                    q.state == ProposalState::AwaitingPublish
                        && q.origin
                            == (ProposalOrigin::Session {
                                session: row.manifest.id.clone(),
                            })
                        && q.to_inputs != p.to_inputs
                })
            {
                local_state = Some("own_change".into());
            } else if strata_deps::find_set(&core.store, repo, &ws.base.deps)?
                .is_some_and(|set| *found != set.inputs_hash)
            {
                local_state = Some("drift".into());
            }
        }
        let policy = core.effective_sync_deps(repo);
        let state = match local_state {
            Some(s) => s,
            None if policy == SyncDeps::Confirm => "waiting_human".into(),
            None => match core.store.deps_auto(p.id)?.map(|a| a.state) {
                Some(strata_store::DepsAutoState::InstallFailed) => "install_failed",
                Some(strata_store::DepsAutoState::Installing) => "installing",
                Some(strata_store::DepsAutoState::Ready | strata_store::DepsAutoState::Applied) => {
                    "ready"
                }
                None if strata_deps::find_set(&core.store, repo, &p.to)?.is_some() => "ready",
                None => "installing",
            }
            .into(),
        };
        let error = if state == "install_failed" {
            core.store.deps_auto(p.id)?.and_then(|a| a.error)
        } else {
            None
        };
        Ok(Some(UpstreamDeps {
            proposal: p.id,
            mode: policy,
            state,
            from: p.from.clone(),
            to: p.to.clone(),
            summary,
            error,
        }))
    }

    /// T2 fills immutable history and package summaries without a request
    /// waiting on it. Errors leave that entry cold; no store writes here.
    pub fn warm(&self, core: &Core) {
        let _catalog = core.admit();
        if let Ok(rows) = core.store.sessions() {
            // Removed sessions will never run another hook to clear their latches.
            let removed: BTreeSet<_> = rows
                .iter()
                .filter(|r| r.lifecycle == Lifecycle::Removed)
                .map(|r| &r.manifest.id)
                .collect();
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .escalations
                .retain(|(id, _), _| !removed.contains(id));
            for row in rows
                .into_iter()
                .filter(|r| r.lifecycle == strata_store::Lifecycle::Active)
            {
                if let Err(e) = self.session(core, &row, ReadMode::Full, |_, _, _| Live::default())
                {
                    tracing::debug!(session = %row.manifest.id, error = %e, "upstream cache warm failed");
                }
            }
        }
    }
}

pub fn is_clean(repos: &BTreeMap<RepoName, RepoUpstream>) -> bool {
    repos.values().all(|r| {
        r.behind == Some(0) && r.deps.is_none() && r.auto.is_none() && r.conflicts.is_empty()
    })
}

fn timestamp(t: &std::time::SystemTime) -> String {
    strata_types::serde_rfc3339::format(t).unwrap_or_default()
}
