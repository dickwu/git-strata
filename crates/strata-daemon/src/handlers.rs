//! daemon.md §5.5: one handler per method. Every handler calls the lower
//! layer's function; the daemon adds only the queue / lock, the confirm
//! order and the reply shape. A handler that panics answers `Failed` when
//! nothing visible may have been written, `Unknown` otherwise; nothing is
//! ever replayed (invariant 6).

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_apfs::{IoSide, classify_io_error};
use strata_gitio::Git;
use strata_overlay::{
    Base, DEFAULT_DIRTY_CAPACITY, Overlay, RestoreRequest, Tracker, WorkspaceRef,
    watch_exclude_paths,
};
use strata_publish::strict::INTERRUPTED;
use strata_search::{GrepOpts, Hit, OverlaySource, Search, Which};
use strata_session::{Layout, SnapshotTrackers};
use strata_store::{PendingSource, PublishPhase, RebasePending};
use strata_types::{
    Action, AgentName, BaseGen, CheckpointReason, Code, CommitOid, ConfirmToken, RepoConfig,
    RepoName, RepoPath, SessionId, SessionManifest, StrataError, WorkspaceState,
};

use crate::confirm_flow::{needs_confirm, recheck, require_validated};
use crate::drain::StoppedBy;
use crate::fetch_after::{alert_attach, report_guard_disabled};
use crate::first_gc::FirstGc;
use crate::locks::{self, RequestScope};
use crate::pass_log;
use crate::resolve;
use crate::rpc::{Params, Reply, Request};
use crate::stages::Subject;
use crate::startup::{Core, Daemon};
use crate::track::{self, drop_tracker, prepare_tool_call};
use crate::{DaemonWarning, Result, RpcReject, STORE_GC_KEEP};

thread_local! {
    /// The handler is about to call (or is inside) a lower-layer function
    /// that may write. A panic from then on is `Unknown`, not `Failed`.
    /// Kept apart from `locks::mark_visible` so that the lower layer's own
    /// lock takes stay bounded (`Busy`) until it really wrote.
    static WRITING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn writing() {
    #[cfg(any(test, feature = "test-seams"))]
    crate::rpc::admission_audit::check();
    WRITING.with(|w| w.set(true));
}

/// What a request is answered with whose handler panicked. `None`: it had not
/// written anything, so it is rejected.
pub(crate) fn panicked(name: &str) -> Option<StrataError> {
    let wrote = WRITING.with(Cell::get) || locks::is_visible();
    wrote.then(|| {
        let message = format!("{name} panicked after it may have written; nothing is replayed");
        StrataError::new(Code::Unknown, message)
            .with_detail(json!({ "reason": "handler_panicked", "method": name }))
    })
}

pub(crate) fn json_of<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// The wire shape of one lease (`ports_ensure` / `ports_reassign`).
fn lease_json(l: &strata_store::DevPortLease) -> Value {
    json!({
        "session": l.session.as_str(),
        "repo": l.repo.as_str(),
        "base": l.base,
        "ports": { "web": l.web(), "connector": l.connector(), "connector_mcp": l.connector_mcp(), "aux": l.aux() },
    })
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn repo_cfg<'c>(core: &'c Core, repo: &RepoName) -> Result<&'c RepoConfig> {
    core.snapshot()?.config.repos.get(repo).ok_or_else(|| {
        StrataError::new(Code::NoSuchRepo, format!("no repo named {repo}"))
            .with_detail(json!({ "repo": repo.as_str() }))
    })
}

pub(crate) fn git_of<'c>(core: &'c Core, repo: &RepoName) -> Result<&'c Git> {
    catalog_git(core.snapshot()?, repo)
}

fn catalog_git<'c>(catalog: &'c crate::catalog::Catalog, repo: &RepoName) -> Result<&'c Git> {
    catalog.gits.get(repo).ok_or_else(|| {
        StrataError::new(Code::NoSuchRepo, format!("no repo named {repo}"))
            .with_detail(json!({ "repo": repo.as_str() }))
    })
}

// One unit per legacy proposal plus affected workspace inspected, shared by the
// whole deps_list call. This also caps ancestry queries, not just proposal count.
const LEGACY_CHANGES_WORK_LIMIT: usize = 16;

/// New proposals record their comparison head. Older rows without `from_head`
/// (pre-v4 and writers predating that fix) use the oldest affected workspace
/// head, labelled on the wire, only if the request's legacy budget suffices.
fn changes_base(
    core: &Core,
    p: &strata_deps::Proposal,
    budget: &mut usize,
) -> Result<Option<(CommitOid, bool)>> {
    if let Some(from) = &p.from_head {
        return Ok(Some((from.clone(), false)));
    }
    Ok(legacy_changes_base(core, p, budget)?.map(|h| (h, true)))
}

fn legacy_changes_base(
    core: &Core,
    p: &strata_deps::Proposal,
    budget: &mut usize,
) -> Result<Option<CommitOid>> {
    let Some(left) = budget.checked_sub(1) else {
        return Ok(None);
    };
    *budget = left;
    let git = git_of(core, &p.repo)?;
    let mut sessions = core.store.sessions()?;
    sessions.sort_by_key(|s| s.created);
    let mut oldest: Option<CommitOid> = None;
    for s in sessions {
        if s.lifecycle == strata_store::Lifecycle::Removed {
            continue;
        }
        let Some(ws) = s.manifest.repos.get(&p.repo) else {
            continue;
        };
        if !ws.tracked || ws.base.deps == p.to {
            continue;
        }
        // Never return a partially selected base when attribution is cut short.
        let Some(left) = budget.checked_sub(1) else {
            return Ok(None);
        };
        *budget = left;
        if oldest.as_ref().is_none_or(|head| head == &ws.head) {
            oldest = Some(ws.head.clone());
        } else if let Some(head) = &oldest
            && git.is_ancestor(&ws.head, head)?
        {
            oldest = Some(ws.head.clone());
        }
    }
    Ok(oldest)
}

fn deps_list(core: &Core, repo: Option<&RepoName>) -> Result<Value> {
    let mut proposals = Vec::new();
    let mut legacy_budget = LEGACY_CHANGES_WORK_LIMIT;
    for p in strata_deps::open_proposals(&core.store, repo)? {
        let mut row = json_of(&p);
        row["mode"] = json_of(&core.effective_sync_deps(&p.repo));
        // Enrichment has no bearing on proposal eligibility or deps_list success.
        let enriched = (|| -> Result<Option<Value>> {
            if p.state != strata_deps::ProposalState::Pending {
                return Ok(None);
            }
            let Some(to) = &p.head else {
                return Ok(None);
            };
            let Some(pass) = core.drain.background("deps_summary") else {
                return Ok(None);
            };
            let Some((from, legacy)) = changes_base(core, &p, &mut legacy_budget)? else {
                return Ok(None);
            };
            let mut changes = json_of(&strata_deps::changes_with_guard(
                git_of(core, &p.repo)?,
                repo_cfg(core, &p.repo)?,
                &from,
                to,
                pass,
            )?);
            if legacy {
                changes["since"] = json!("session_base");
            }
            Ok(Some(changes))
        })();
        match enriched {
            Ok(Some(changes)) => row["changes"] = changes,
            Err(e) => tracing::debug!(proposal = p.id.get(), error = %e, "deps summary omitted"),
            Ok(None) => {}
        }
        proposals.push(row);
    }
    Ok(json!({ "proposals": proposals }))
}

/// The repo's configuration with the pinned (effective) safety flags.
fn effective_cfg(core: &Core, repo: &RepoName) -> Result<RepoConfig> {
    Ok(repo_cfg(core, repo)?.clone())
}

/// rm-followups R2: how an rm that did not remove its session ended, for
/// `status` (still under the session's queue place). A refusal before
/// anything changed is `Refused`. `Unknown` is `Refused` on a session that
/// is still `Active` (a failed holder scan or git read touched nothing), and
/// otherwise `Failed`: it says "after teardown began". Other errors (no such
/// session, a bad token, …) say nothing about the session and are not
/// recorded. A failed write is logged, never the reply. `by` names an attempt
/// that was not the agent's own (auto-close §4).
fn record_rm_attempt(core: &Core, s: &SessionId, e: &StrataError, by: Option<&Value>) {
    let outcome = match e.code {
        Code::Dirty | Code::OpenFiles => strata_store::RmOutcome::Refused,
        Code::Unknown => match core.store.session(s) {
            Ok(Some(r)) if r.lifecycle == strata_store::Lifecycle::Active => {
                strata_store::RmOutcome::Refused
            }
            _ => strata_store::RmOutcome::Failed,
        },
        _ => return,
    };
    let mut detail = json!({ "code": json_of(&e.code), "message": e.message, "detail": e.detail });
    if let (Some(d), Some(Value::Object(by))) = (detail.as_object_mut(), by) {
        d.extend(by.clone());
    }
    let a = strata_store::RmAttempt {
        session: s.clone(),
        at: SystemTime::now(),
        outcome,
        detail,
    };
    if let Err(w) = core.store.record_rm_attempt(&a) {
        tracing::warn!(session = %s, error = %w.message, "recording the rm outcome failed");
    }
}

/// The session's recorded workspace of `repo`.
fn workspace(core: &Core, s: &SessionId, repo: &RepoName) -> Result<WorkspaceState> {
    let Some(rec) = core.store.session(s)? else {
        return Err(
            StrataError::new(Code::NoSuchSession, format!("no session {s}"))
                .with_detail(json!({ "session": s.as_str() })),
        );
    };
    rec.manifest
        .repos
        .get(repo)
        .cloned()
        .ok_or_else(|| StrataError::not_in_session(s.as_str(), repo.as_str()))
}

/// A base generation with its manifest and exported directory.
fn base_of(core: &Core, g: &BaseGen) -> Result<Base> {
    let m = core.store.manifest(&g.repo, &g.tree)?.ok_or_else(|| {
        StrataError::new(
            Code::Unknown,
            format!(
                "the manifest of base {} of {} is missing",
                g.tree.as_str(),
                g.repo
            ),
        )
        .with_detail(json!({ "reason": "base_manifest_missing", "repo": g.repo.as_str() }))
    })?;
    Ok(Base {
        dir: core.store.base_dir(g),
        r#gen: g.clone(),
        manifest: Arc::new(m),
    })
}

// ---- trackers (§5.4, I8) ---------------------------------------------------

struct Tracked {
    root: PathBuf,
    generation: Option<u64>,
    inputs: Option<(String, String)>,
    config_hash: String,
    watching: bool,
    tracker: Tracker,
}

/// One `Tracker` per (session, repo), taken out only by a request that
/// holds the session queue and put back when it is done. Also search's
/// `OverlaySource`: the tracker's last overlay when it is on the current
/// base, else a cold `reconcile_full` (read only).
pub struct Trackers<'a> {
    core: &'a Core,
    map: Mutex<BTreeMap<(SessionId, RepoName), Tracked>>,
}

#[cfg(test)]
#[path = "../tests/unit/upstream_tracker.rs"]
mod upstream_tracker_tests;

#[cfg(test)]
#[path = "../tests/unit/catch_up_failure.rs"]
mod catch_up_failure_tests;

fn watch_excludes(core: &Core, repo: &RepoName) -> Vec<RepoPath> {
    match core.snapshot().ok().and_then(|s| {
        s.config
            .repos
            .get(repo)
            .map(|c| (c.deps_dirs.clone(), c.seed_caches.clone()))
    }) {
        Some((deps, caches)) => watch_exclude_paths(&deps, &caches),
        None => watch_exclude_paths(&[], &[]),
    }
}

impl<'a> Trackers<'a> {
    pub fn new(core: &'a Core) -> Trackers<'a> {
        Trackers {
            core,
            map: Mutex::new(BTreeMap::new()),
        }
    }

    /// The loops stop between workspaces on shutdown, or when a drain asks
    /// background work to yield; what is left waits for the next pass.
    fn halted(&self) -> bool {
        self.core.locks.is_shut_down() || self.core.drain.drain_requested()
    }

    /// The caller holds `s`'s queue.
    fn take(&self, s: &SessionId, repo: &RepoName, ws: &WorkspaceState) -> Tracked {
        let generation = self
            .core
            .store
            .session(s)
            .ok()
            .flatten()
            .and_then(|r| r.workspaces.get(repo).map(|w| w.generation));
        let old = guard(&self.map).remove(&(s.clone(), repo.clone()));
        let mut t = match old {
            Some(t) if t.root == ws.path => t,
            Some(t) => {
                drop_tracker(t.tracker);
                Tracked {
                    root: ws.path.clone(),
                    generation,
                    inputs: None,
                    config_hash: String::new(),
                    watching: false,
                    tracker: Tracker::new(&ws.path, DEFAULT_DIRTY_CAPACITY),
                }
            }
            None => Tracked {
                root: ws.path.clone(),
                generation,
                inputs: None,
                config_hash: String::new(),
                watching: false,
                tracker: Tracker::new(&ws.path, DEFAULT_DIRTY_CAPACITY),
            },
        };
        let config_hash = self.core.cfg_hash(repo).unwrap_or_default();
        if t.config_hash != config_hash
            || t.generation != generation
            || t.tracker.last().is_some_and(|o| o.base != ws.base)
        {
            t.tracker.reset();
            t.watching = false;
        }
        t.generation = generation;
        t.config_hash = config_hash;
        if !t.watching {
            t.watching = track::watch_or_full(&mut t.tracker, &watch_excludes(self.core, repo));
        }
        t
    }

    fn put(&self, s: &SessionId, repo: &RepoName, mut t: Tracked) {
        // Fill alongside the existing scan, never from an upstream read.
        // An error/missing scan leaves classification unknown.
        t.inputs = t
            .tracker
            .base()
            .filter(|_| !t.tracker.needs_full())
            .and_then(|base| {
                let cfg = self
                    .core
                    .snapshot()
                    .expect("operation pinned")
                    .config
                    .repos
                    .get(repo)?;
                let git = self
                    .core
                    .snapshot()
                    .expect("operation pinned")
                    .gits
                    .get(repo)?;
                Some((
                    strata_deps::inputs_hash(cfg, git, &t.root).ok()?,
                    strata_deps::inputs_hash(cfg, git, &self.core.store.base_dir(base)).ok()?,
                ))
            });
        if let Some(old) = guard(&self.map).insert((s.clone(), repo.clone()), t) {
            drop_tracker(old.tracker);
        }
    }

    /// Run `f` with the Trackers of `m`'s tracked repos and put them back.
    /// The caller holds the session's queue.
    pub(crate) fn lend<T>(
        &self,
        m: &SessionManifest,
        f: impl FnOnce(SnapshotTrackers<'_>) -> T,
    ) -> T {
        let tracked = m.repos.iter().filter(|(_, ws)| ws.tracked);
        let mut out: Vec<(&RepoName, Tracked)> = tracked
            .map(|(repo, ws)| (repo, self.take(&m.id, repo, ws)))
            .collect();
        let lent = out.iter_mut();
        let r = f(lent
            .map(|(repo, t)| (repo.clone(), &mut t.tracker))
            .collect());
        for (repo, t) in out {
            self.put(&m.id, repo, t);
        }
        r
    }

    /// §5/NB9/NB11: no scan, no checkpoint, no publish watermark. An
    /// absent, checked-out, reset or stale Tracker is conservatively dirty.
    pub fn unpublished(
        &self,
        s: &SessionId,
        repo: &RepoName,
        ws: &WorkspaceState,
        generation: u64,
        flush: bool,
    ) -> bool {
        self.live(s, repo, ws, generation, flush).unpublished
    }

    pub(crate) fn live(
        &self,
        s: &SessionId,
        repo: &RepoName,
        ws: &WorkspaceState,
        generation: u64,
        flush: bool,
    ) -> crate::upstream::Live {
        let Ok(map) = self.map.try_lock() else {
            return Default::default();
        };
        let Some(t) = map.get(&(s.clone(), repo.clone())) else {
            return Default::default();
        };
        let ready = track::ready_for_upstream(&t.tracker, flush);
        if t.config_hash != self.core.cfg_hash(repo).unwrap_or_default()
            || !t.watching
            || t.root != ws.path
            || t.generation != Some(generation)
            || !ready
            || t.tracker.base() != Some(&ws.base)
            || t.tracker.last().is_none()
        {
            return Default::default();
        }
        crate::upstream::Live {
            // Historical checkpoints remain restorable, including edits
            // reverted or already published on a newer base. Only the live
            // overlay on this reconciled base is unpublished work (F1).
            unpublished: !t.tracker.last().is_some_and(|o| o.entries.is_empty()),
            inputs: t.inputs.clone(),
        }
    }

    /// After an accepted move (the caller holds `s`'s queue): reset the
    /// Tracker, then watch again (§5.5 `resolve_move`).
    pub(crate) fn restart(&self, s: &SessionId, repo: &RepoName) {
        let old = guard(&self.map).remove(&(s.clone(), repo.clone()));
        if let Some(mut t) = old {
            t.tracker.reset();
            t.watching = track::watch_or_full(&mut t.tracker, &watch_excludes(self.core, repo));
            self.put(s, repo, t);
        }
    }

    /// Drop every tracker of `s` (rm), on the request thread.
    fn drop_session(&self, s: &SessionId) {
        let gone: Vec<Tracked> = {
            let mut m = guard(&self.map);
            let keys: Vec<_> = m.keys().filter(|(id, _)| id == s).cloned().collect();
            keys.into_iter().filter_map(|k| m.remove(&k)).collect()
        };
        for t in gone {
            drop_tracker(t.tracker);
        }
    }

    /// Drop every tracker (shutdown), on the calling thread.
    pub fn clear(&self) {
        let all = std::mem::take(&mut *guard(&self.map));
        for (_, t) in all {
            drop_tracker(t.tracker);
        }
    }

    /// The tracked workspaces of every Active session.
    fn tracked(&self) -> Vec<(SessionId, RepoName)> {
        let Ok(all) = self.core.store.sessions() else {
            return Vec::new();
        };
        all.into_iter()
            .filter(|r| r.lifecycle == strata_store::Lifecycle::Active)
            .flat_map(|r| {
                let id = r.manifest.id.clone();
                r.manifest
                    .repos
                    .into_iter()
                    .filter(|(_, w)| w.tracked)
                    .map(move |(repo, _)| (id.clone(), repo))
            })
            .collect()
    }

    /// §5.1 step 13: a Tracker that watches for every existing tracked
    /// workspace. Only for a session whose queue is free right now (a busy
    /// one gets its Tracker from the request that holds it).
    pub fn watch_tracked(&self) {
        let _catalog = self.core.admit();
        for (s, repo) in self.tracked() {
            if self.halted() {
                return;
            }
            let _ = self.core.locks.try_session(&s, "reconcile", || {
                let ws = workspace(self.core, &s, &repo)?;
                let t = self.take(&s, &repo, &ws);
                self.put(&s, &repo, t);
                Ok(())
            });
        }
    }

    /// §5.9, one pass: for every tracked workspace whose session queue is
    /// free, a full scan through its Tracker (`compute` with no dirty list
    /// walks the whole tree, so an event that never arrived is found) that
    /// refreshes the cache and writes no checkpoint (D16). Busy sessions
    /// are skipped and listed. Then gc per repo under its write lock.
    pub fn reconcile_once(&self) -> Value {
        let _catalog = self.core.admit();
        let core = self.core;
        let (mut scanned, mut skipped, mut failed, mut gc) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (s, repo) in self.tracked() {
            if self.halted() {
                break;
            }
            let r = core.locks.try_session(&s, "reconcile", || {
                let ws = workspace(core, &s, &repo)?;
                let base = base_of(core, &ws.base)?;
                let wref = WorkspaceRef {
                    session: &s,
                    repo: &repo,
                    root: &ws.path,
                    config: repo_cfg(core, &repo)?,
                    git: git_of(core, &repo)?,
                    store: &core.store,
                };
                let mut t = self.take(&s, &repo, &ws);
                let r = strata_overlay::compute(&wref, &base, &mut t.tracker, None);
                self.put(&s, &repo, t);
                r
            });
            let at = json!({ "session": s.as_str(), "repo": repo.as_str() });
            match r {
                None => skipped.push(json!({ "session": s.as_str(), "repo": repo.as_str(), "holder": core.locks.in_flight(&s) })),
                Some(Ok(scan)) => scanned.push(json!({ "session": s.as_str(), "repo": repo.as_str(), "changed": json_of(&scan.changed) })),
                Some(Err(e)) => failed.push(json!({ "at": at, "error": json_of(&e) })),
            }
        }
        for repo in core
            .snapshot()
            .expect("operation pinned")
            .config
            .repos
            .keys()
        {
            if core.locks.is_shut_down() {
                break;
            }
            match pass_log::gc_repo(core, repo) {
                Ok(_) => gc.push(json!({ "repo": repo.as_str(), "ok": true })),
                Err(e) => {
                    gc.push(json!({ "repo": repo.as_str(), "ok": false, "error": json_of(&e) }))
                }
            }
        }
        json!({ "at": json_of(&SystemTime::now()), "scanned": scanned, "skipped": skipped, "failed": failed, "gc": gc })
    }

    /// What the workspace holds against its base, by a full walk through its
    /// Tracker. The caller holds `s`'s queue.
    pub(crate) fn scan(&self, s: &SessionId, repo: &RepoName) -> Result<Overlay> {
        let core = self.core;
        let ws = workspace(core, s, repo)?;
        let base = base_of(core, &ws.base)?;
        let wref = WorkspaceRef {
            session: s,
            repo,
            root: &ws.path,
            config: repo_cfg(core, repo)?,
            git: git_of(core, repo)?,
            store: &core.store,
        };
        let mut t = self.take(s, repo, &ws);
        let r = strata_overlay::compute(&wref, &base, &mut t.tracker, None);
        self.put(s, repo, t);
        r.map(|scan| scan.overlay)
    }

    /// [`Trackers::scan`] while `s`'s queue is free, else a cold read-only
    /// walk. Never waits.
    pub(crate) fn look(&self, s: &SessionId, repo: &RepoName) -> Result<Overlay> {
        let warm = self
            .core
            .locks
            .try_session(s, "reconcile", || self.scan(s, repo));
        match warm {
            Some(Ok(o)) => Ok(o),
            _ => self.cold(s, repo),
        }
    }

    fn cold(&self, s: &SessionId, repo: &RepoName) -> Result<Overlay> {
        let ws = workspace(self.core, s, repo)?;
        let base = base_of(self.core, &ws.base)?;
        let wref = WorkspaceRef {
            session: s,
            repo,
            root: &ws.path,
            config: repo_cfg(self.core, repo)?,
            git: git_of(self.core, repo)?,
            store: &self.core.store,
        };
        strata_overlay::reconcile_full(&wref, &base)
    }
}

/// Review M2: search must see the workspace as it is now, not the overlay
/// the Tracker cached at the last checkpoint (a file created, deleted or
/// renamed since, or an ignore rule changed, would be missing or stale).
/// So `last` never returns the cache as is. With the session queue free
/// right now it takes the Tracker and runs a full-walk `compute(.., None)`:
/// the cache keeps unchanged files from being read again, it writes
/// nothing to the Store or the workspace, and it does not depend on
/// FSEvents having delivered (flush is not a barrier). If a request holds
/// the queue (the Tracker is checked out), a cold `reconcile_full`, read
/// only. Never waits for the queue [实现时补的决定].
impl OverlaySource for Trackers<'_> {
    fn last(&self, session: &SessionId, repo: &RepoName) -> Option<Overlay> {
        self.look(session, repo).ok()
    }

    fn needs_full(&self, session: &SessionId, repo: &RepoName) -> bool {
        guard(&self.map)
            .get(&(session.clone(), repo.clone()))
            .is_none_or(|t| t.tracker.needs_full())
    }
}

/// `NoSuchProposal` for a proposal that is no longer Pending; `detail.state`
/// is its state, plus the replacement when `ensure_target` filed one.
fn not_pending(
    p: &strata_deps::Proposal,
    replacement: Option<&strata_deps::Proposal>,
) -> StrataError {
    let mut d = json!({ "proposal": p.id.get(), "state": json_of(&p.state) });
    if let Some(r) = replacement {
        d["replacement"] = json_of(r);
    }
    StrataError::new(
        Code::NoSuchProposal,
        format!("proposal {} is not pending", p.id.get()),
    )
    .with_detail(d)
}

/// Admission excludes new publishers and pushers for the whole guarded gc.
/// A request that finished since the client's status read can still have
/// left an unknown outcome. Read the store directly so errors fail closed.
fn check_gc_outcomes(core: &Core) -> Result<()> {
    let open = core.store.open_publishes().map_err(|error| {
        StrataError::new(Code::Busy, "could not read publish outcomes")
            .with_detail(json!({ "reason": "unsure", "error": error }))
    })?;
    let publishes: Vec<_> = open
        .iter()
        .filter(|p| p.phase == PublishPhase::Unknown)
        .map(|p| p.group.id)
        .collect();
    let pushes: BTreeSet<_> = core
        .warnings
        .snapshot()
        .into_iter()
        .filter_map(|w| match w {
            DaemonWarning::UnknownPush { repo, .. } => Some(repo),
            _ => None,
        })
        .collect();
    if !publishes.is_empty() || !pushes.is_empty() {
        return Err(StrataError::new(Code::Busy, "the outcome of a publish or push is unknown")
            .with_detail(json!({ "reason": "unknown_outcome", "publishes": publishes, "pushes": pushes })));
    }
    if !open.is_empty() {
        return Err(StrataError::new(Code::Busy, "a publish is running")
            .with_detail(json!({ "reason": "publishing" })));
    }
    Ok(())
}

/// Paths git links name that the store has no row for: alternates and
/// gitdir / commondir links of every shadow repo and every configured
/// repo. `gc_trash` refuses a trash entry any of them points into.
fn trash_refs(core: &Core) -> Vec<PathBuf> {
    fn links(git_dir: &Path, out: &mut Vec<PathBuf>) {
        let mut read = |f: PathBuf, base: &Path| {
            if let Ok(t) = fs::read_to_string(&f) {
                for l in t
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                {
                    out.push(base.join(l));
                }
            }
        };
        read(
            git_dir.join("objects/info/alternates"),
            &git_dir.join("objects"),
        );
        read(git_dir.join("commondir"), git_dir);
        if let Ok(d) = fs::read_dir(git_dir.join("worktrees")) {
            for w in d.flatten() {
                let w = w.path();
                read(w.join("gitdir"), &w);
                read(w.join("commondir"), &w);
            }
        }
    }
    let mut out = Vec::new();
    let repos = core.config.paths.root.join("sessions/.repos");
    if let Ok(d) = fs::read_dir(&repos) {
        for s in d.flatten() {
            if let Ok(g) = fs::read_dir(s.path()) {
                for r in g.flatten() {
                    links(&r.path(), &mut out);
                }
            }
        }
    }
    for rc in core
        .snapshot()
        .expect("operation pinned")
        .config
        .repos
        .values()
    {
        links(&rc.path.join(".git"), &mut out);
    }
    out
}

// ---- the server ------------------------------------------------------------

/// The handlers over one running [`Daemon`].
pub struct Server<'d, 'a> {
    pub(crate) d: &'d Daemon<'a>,
    pub(crate) trackers: &'d Trackers<'a>,
    search: Search<'d>,
}

/// Who asks [`Server::remove_session`]. A close has no token to pass and cannot
/// grow a discard argument: it runs `remove_strict`, which takes neither.
pub(crate) enum RemoveCall {
    Agent {
        discard: bool,
        token: Option<strata_types::ConfirmToken>,
    },
    /// `by` goes on the session's `last_rm`, so `status` says whose attempt it was.
    AutoClose {
        upstream: strata_types::Upstream,
        by: Value,
    },
}

/// Serve `d` with every handler until it stops; trackers are dropped on
/// this thread afterwards. Alongside the accept loop runs the §5.9
/// reconcile loop (step 13's watchers first, then a pass every
/// `opts.reconcile_every`); it ends with the accept loop and is joined
/// before the trackers are dropped (review M1).
pub fn serve(
    d: &Daemon<'_>,
    listener: &std::os::unix::net::UnixListener,
    external: &AtomicBool,
) -> Result<()> {
    let trackers = Trackers::new(d.core);
    let done = AtomicBool::new(false);
    let r = std::thread::scope(|s| {
        let server = Server::new(d, &trackers);
        s.spawn(|| {
            reconcile_loop(d, &trackers, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        s.spawn(|| {
            old_tree_loop(d, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        s.spawn(|| {
            catch_up_loop(d, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        s.spawn(|| {
            crate::purge::run(d.core, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        s.spawn(|| {
            crate::notify::run(d.core, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        s.spawn(|| {
            crate::reload::run(d.core, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        s.spawn(|| {
            crate::archive::run(d.core, &|| {
                done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
            })
        });
        crate::memory::worker::start(s, d.core, || {
            done.load(Ordering::SeqCst) || d.stopping() || external.load(Ordering::SeqCst)
        });
        let r = server.serve(listener, external, &|_| {});
        done.store(true, Ordering::SeqCst);
        r
    });
    trackers.clear();
    r
}

/// §5.9 on its own thread: watch existing tracked workspaces and give up what
/// a former daemon left of its snapshots, then one
/// [`Trackers::reconcile_once`] every `reconcile_every` until `stop`. The
/// wait is checked every 20 ms, so shutdown never waits for an interval;
/// a pass in progress finishes (its queue / lock takes fail `ReadOnly`
/// once the locks are shut down). A panicking pass is recorded, not fatal.
fn reconcile_loop(d: &Daemon<'_>, trackers: &Trackers<'_>, stop: &dyn Fn() -> bool) {
    let every = d.core.opts.reconcile_every;
    let mut watch_pending = true;
    let mut sweep_pending = true;
    let mut seeds_at = std::time::Instant::now();
    loop {
        let next = std::time::Instant::now() + every;
        loop {
            if stop() {
                return;
            }
            let now = std::time::Instant::now();
            if watch_pending && let Some(_pass) = d.core.drain.background("watch_tracked") {
                trackers.watch_tracked();
                watch_pending = false;
            }
            if sweep_pending && let Some(_pass) = d.core.drain.background("snapshot_sweep") {
                crate::snapshot::sweep_pass(d);
                sweep_pending = false;
            }
            if now >= seeds_at
                && let Some(_pass) = d.core.drain.background("refresh_seeds")
            {
                let _ = catch_unwind(AssertUnwindSafe(|| refresh_seeds_pass(d)));
                seeds_at = std::time::Instant::now() + crate::SEED_REFRESH_EVERY;
            }
            if now >= next {
                break;
            }
            std::thread::sleep((next - now).min(std::time::Duration::from_millis(20)));
        }
        if let Some(_pass) = d.core.drain.background("reconcile") {
            // Before the gc in there, which may then take what they kept.
            let snapshots = crate::snapshot::sweep_pass(d);
            let mut last = catch_unwind(AssertUnwindSafe(|| trackers.reconcile_once()))
                .unwrap_or_else(|_| json!({ "at": json_of(&SystemTime::now()), "panicked": true }));
            last["snapshots"] = snapshots;
            d.reconciled(last);
        }
        // A drain may have stopped the size scan with keys left queued.
        d.du.resume_if_queued();
    }
}

/// rm-followups §1.6 T2 on its own thread (started by `serve`, so after
/// startup's recover and reconstruction): each repo's first gc ([`FirstGc`])
/// and one [`catch_up_pass`] at once, then one every `opts.catch_up_every`
/// until `stop` (checked every 20 ms). A panicking pass is logged, not fatal.
fn catch_up_loop(d: &Daemon<'_>, stop: &dyn Fn() -> bool) {
    let every = d.core.opts.catch_up_every;
    let mut first_gc = FirstGc::new(d.core);
    loop {
        first_gc.run(d.core, stop);
        if stop() {
            return;
        }
        if catch_unwind(AssertUnwindSafe(|| catch_up_pass(d, SystemTime::now()))).is_err() {
            tracing::warn!("the catch-up pass panicked");
        }
        let next = std::time::Instant::now() + every;
        loop {
            if stop() {
                return;
            }
            let now = std::time::Instant::now();
            if now >= next {
                break;
            }
            std::thread::sleep((next - now).min(std::time::Duration::from_millis(20)));
        }
    }
}

/// One repo's share of a [`catch_up_pass`]: `Err` when the repo was
/// skipped, else each row's session and outcome.
pub type RepoCatchUp = Result<Vec<(SessionId, Result<strata_publish::pending::CatchUp>)>>;

/// How long the work of others can keep a session behind.
const OTHERS_FIRST: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// What a user waits for comes before T2's moves. A move's flag goes up when a
/// request queues for its session or its repo (a checkpoint waits instead, see
/// [`locks::with_yield_to_requests`]), when a publish or a sync of any repo comes
/// in, and when a drain is requested. The row's next turn starts the move over.
/// After [`OTHERS_FIRST`] a publish or a sync elsewhere no longer stops it. A
/// session that is not in use does not follow main at all.
///
/// `publish` and `sync` refuse a checkout whose commit a push has replaced until it
/// is moved. If that move gave way to them, they would be refused, however often
/// they try. So they wait for it, and it does not give way to work elsewhere.
struct UserFirst<'a> {
    core: &'a Core,
    pass: &'a crate::drain::Background,
    now: SystemTime,
}

impl strata_publish::pending::Pace for UserFirst<'_> {
    fn turn(&self, row: &RebasePending, needed: bool, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
        if self.pass.should_yield() {
            return;
        }
        let checkout = (row.session.clone(), row.repo.clone());
        if needed {
            let stop = self.pass.move_flag(StoppedBy::Nothing);
            locks::with_yield_to_others(stop.clone(), checkout, || f(&stop));
            return;
        }
        let behind = self.now.duration_since(row.first_at).unwrap_or_default();
        let stop = self.pass.move_flag(if behind < OTHERS_FIRST {
            StoppedBy::UserWork(Some(checkout))
        } else {
            StoppedBy::OwnPublish(checkout)
        });
        locks::with_yield_to_requests(stop.clone(), || f(&stop));
    }

    fn in_use(&self, session: &SessionId) -> bool {
        self.core.usage.in_use(&self.core.store, session)
    }
}

/// One T2 pass over every configured repo, as of `now` (tests pass a
/// later clock). Each repo's locks are taken without waiting
/// ([`PublishLocksNoWait`]); a repo whose lock is busy is skipped this
/// pass. A move gives way to requests ([`UserFirst`]). Returns what happened
/// to each row, per repo.
pub fn catch_up_pass(d: &Daemon<'_>, now: SystemTime) -> Vec<(RepoName, RepoCatchUp)> {
    let core = d.core;
    let Some(pass) = core.drain.background("catch_up") else {
        return Vec::new();
    };
    let _catalog = core.admit();
    // Status-bar §11.2: its moves and base builds show in `activity`.
    let entered = crate::activity::enter_background(core, "catch_up");
    let mut out = Vec::new();
    for repo in core
        .snapshot()
        .expect("operation pinned")
        .config
        .repos
        .keys()
    {
        // A drain asked for a stop: the repos left are retried by the next pass.
        if pass.should_yield() {
            break;
        }
        let r = (|| {
            let rc = effective_cfg(core, repo)?;
            let git = git_of(core, repo)?;
            let deps = strata_deps::Ctx {
                store: &core.store,
                paths: &core.config.paths,
                repo,
                cfg: &rc,
                git,
                env: &core.env,
                locks: &core.locks,
            };
            let locks = PublishLocksNoWait {
                locks: &core.locks,
                du: &d.du,
                pins: core,
            };
            let ctx = strata_publish::Ctx {
                store: &core.store,
                git,
                cfg: &rc,
                repo,
                deps: &deps,
                locks: &locks,
                sessions: &d.sessions,
            };
            let pace = UserFirst {
                core,
                pass: &pass,
                now,
            };
            let warm = |main: &strata_publish::main_follow::PreparedMain| {
                let stop = pass.move_flag(StoppedBy::UserWork(None));
                strata_apfs::with_walk_stop(stop, || core.upstream.warm_edits(core, &deps, main))
            };
            // Its steps between the moves are short, so a request waits for
            // them instead of being refused (`Locks::try_repo_yielded`).
            locks::with_yield_to_requests(Arc::default(), || {
                strata_publish::pending::catch_up_with_preview(&ctx, now, &pace, warm)
            })
        })();
        match &r {
            Err(e) if e.code == Code::Busy => {
                tracing::debug!(repo = %repo, "catch-up: the repo is busy; skipped")
            }
            Err(e) => tracing::warn!(repo = %repo, error = %e.message, "catch-up failed"),
            Ok(rows) => {
                for (s, o) in rows {
                    match o {
                        Ok(o) => {
                            tracing::debug!(repo = %repo, session = %s, outcome = ?o, "catch-up")
                        }
                        Err(e) => {
                            tracing::warn!(repo = %repo, session = %s, error = %e.message, "catch-up attempt failed")
                        }
                    }
                }
            }
        }
        out.push((repo.clone(), r));
    }
    if let Some((at, e)) = first_failure(&out) {
        entered.failed(at, e);
    }
    if !pass.should_yield() {
        core.upstream.warm(core);
    }
    out
}

/// The first thing that went wrong in a pass, and where. What was busy is tried
/// again, and a session that was removed meanwhile needs no move.
fn first_failure(pass: &[(RepoName, RepoCatchUp)]) -> Option<(Subject, &StrataError)> {
    fn told<'e>(
        session: Option<&SessionId>,
        repo: &RepoName,
        e: &'e StrataError,
    ) -> Option<(Subject, &'e StrataError)> {
        let at = Subject {
            session: session.cloned(),
            repo: Some(repo.clone()),
        };
        (!matches!(e.code, Code::Busy | Code::NoSuchSession)).then_some((at, e))
    }
    pass.iter().find_map(|(repo, result)| match result {
        Ok(rows) => rows
            .iter()
            .find_map(|(s, moved)| told(Some(s), repo, moved.as_ref().err()?)),
        Err(e) => told(None, repo, e),
    })
}

/// How long a queued old tree whose session was busy waits before it is
/// tried again.
const OLD_TREE_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// status-perf A1 and new-lock §3 on its own thread (started by `serve`,
/// after startup's recover): first the half-retired sweep and a queue of
/// every existing old tree, then one claimed old tree at a time, judged in
/// phases that walk holding no lock ([`strata_session::OldTreeLocks`] is
/// [`WorkerLocks`]); a busy, yielded or deferred claim is retried after
/// [`OLD_TREE_RETRY`]. `stop` reaches into the walks: a judgement in
/// progress gives up and writes no verdict.
fn old_tree_loop(d: &Daemon<'_>, stop: &(dyn Fn() -> bool + Sync)) {
    old_tree_loop_with_retry(d, stop, OLD_TREE_RETRY, || {});
}

#[cfg(feature = "test-seams")]
pub fn test_old_tree_loop(
    d: &Daemon<'_>,
    stop: &(dyn Fn() -> bool + Sync),
    retry: std::time::Duration,
    after_admit: &(dyn Fn() + Sync),
) {
    old_tree_loop_with_retry(d, stop, retry, after_admit);
}

fn old_tree_loop_with_retry(
    d: &Daemon<'_>,
    stop: &(dyn Fn() -> bool + Sync),
    retry_delay: std::time::Duration,
    after_admit: impl Fn(),
) {
    // Background work: this thread's disk I/O at utility priority (du's
    // workers no longer are: see `du::worker_io`).
    crate::du::utility_io();
    // Walks yield for a reversible drain as well as for shutdown. Only
    // shutdown ends the worker and wakes it out of an idle claim.
    let halt = Arc::new(AtomicBool::new(false));
    let drain = &d.core.drain;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop() {
                halt.store(drain.drain_requested(), Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            halt.store(true, Ordering::SeqCst);
            d.sessions.stop_old_tree_claims();
        });
        let mut sweep_at = std::time::Instant::now();
        while !stop() {
            if std::time::Instant::now() >= sweep_at
                && let Some(_pass) = d.core.drain.background("old_tree_sweep")
            {
                let _ = catch_unwind(AssertUnwindSafe(|| old_tree_startup(d, &halt)));
                sweep_at = std::time::Instant::now() + crate::RECONCILE_EVERY;
            }
            let Some(claim) = d
                .sessions
                .claim_old_tree(std::time::Duration::from_millis(100))
            else {
                continue;
            };
            // new-lock §3.1: the background pass is held across all phases.
            let Some(_pass) = d.core.drain.background("old_tree_check") else {
                d.sessions.release_old_tree_claim(claim, true);
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            };
            let _catalog = d.core.admit();
            after_admit();
            // §3.5: the claim shows as an `old_tree_check` activity.
            let _observe = crate::activity::enter_background(d.core, "old_tree_check");
            let key = claim.key.clone();
            let (claim_path, claim_ino) = (claim.path.clone(), claim.ino);
            let locks = WorkerLocks { core: d.core };
            // A panic ends the claim through its drop guard.
            let r = catch_unwind(AssertUnwindSafe(|| {
                d.sessions
                    .run_old_tree_claim(claim, &locks, &halt, retry_delay)
            }));
            // A drain stopped the walk (not a shutdown): it wrote no verdict,
            // so the claim goes back in the queue for after the drain.
            if matches!(
                r,
                Ok(Ok(strata_session::OldTreeOutcome::Skipped("stopped")))
            ) && !stop()
            {
                d.sessions
                    .requeue_old_tree(key.clone(), claim_path, claim_ino);
            }
            match r {
                Ok(Err(e)) if e.code != Code::Busy => {
                    tracing::warn!(session = %key.session, repo = %key.repo, n = key.n, error = %e.message, "old tree check failed")
                }
                Err(_) => {
                    tracing::warn!(session = %key.session, repo = %key.repo, n = key.n, "old tree check panicked")
                }
                _ => {}
            }
        }
    });
}

/// new-lock §3.1: the old-tree worker's takes. Phase 0's session place
/// yields to a request that queues for it (its walk-stop flag); phase 2's
/// repo lock waits at most the lock wait and gives up once a foreground
/// guard registers (`abort`, woken by [`crate::locks::Locks::wake_repo`]).
/// Both show as `old_tree`.
struct WorkerLocks<'c> {
    core: &'c Core,
}

impl strata_session::OldTreeLocks for WorkerLocks<'_> {
    fn try_session(
        &self,
        session: &SessionId,
        yielding: bool,
        f: &mut dyn FnMut(),
    ) -> Option<Result<()>> {
        if !yielding {
            return self.core.locks.try_session(session, "old_tree", || {
                f();
                Ok(())
            });
        }
        let flag = Arc::new(AtomicBool::new(false));
        crate::locks::with_yield(flag.clone(), || {
            self.core.locks.try_session(session, "old_tree", || {
                strata_apfs::with_walk_stop(flag.clone(), || {
                    f();
                    Ok(())
                })
            })
        })
    }

    fn repo_bounded(
        &self,
        repo: &RepoName,
        abort: &dyn Fn() -> bool,
        f: &mut dyn FnMut(),
    ) -> Result<()> {
        self.core.locks.repo_abortable(repo, "old_tree", abort, || {
            f();
            Ok(())
        })
    }
}

/// The start of [`old_tree_loop`]: the half-retired sweep of every active
/// session (busy ones are skipped this time), then every old tree queued.
fn old_tree_startup(d: &Daemon<'_>, flag: &Arc<AtomicBool>) {
    let _catalog = d.core.admit();
    let Ok(ids) = d.sessions.list() else { return };
    for id in ids {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        let repos: Vec<RepoName> = match d.core.store.session(&id) {
            Ok(Some(rec)) => rec.manifest.repos.keys().cloned().collect(),
            _ => continue,
        };
        let yielded = Arc::new(AtomicBool::new(false));
        let _ = crate::locks::with_yield(yielded.clone(), || {
            d.core.locks.try_session(&id, "old_tree", || {
            for repo in &repos {
                if flag.load(Ordering::SeqCst) || yielded.load(Ordering::SeqCst) { break; }
                match d.core.locks.try_repo(repo, "old_tree", || {
                    strata_apfs::with_walk_stop(flag.clone(), || strata_apfs::with_walk_stop(yielded.clone(), ||
                        d.sessions.sweep_half_retired(&id, repo)))
                }) {
                    Ok(done) => {
                        for p in done {
                            tracing::info!(session = %id, repo = %repo, path = %p.display(), "retired a half-retired admin dir");
                        }
                    }
                    Err(e) if e.code == Code::Busy => tracing::debug!(session = %id, repo = %repo, "half-retired sweep: repo busy; skipped"),
                    Err(e) => tracing::warn!(session = %id, repo = %repo, error = %e.message, "half-retired sweep failed"),
                }
            }
            Ok(())
        })
        });
        if yielded.load(Ordering::SeqCst) {
            break;
        }
    }
    if let Err(e) = d.sessions.queue_all_old_trees() {
        tracing::warn!(error = %e.message, "could not queue the old trees");
    }
}

/// Seed refresh: keep every active session's untouched seed copies equal
/// to the main checkout's files (`Sessions::refresh_seeds`). A session busy
/// with a request is skipped until the next pass; errors are skipped too
/// (`status` keeps reporting `SeedStale`). Never reads file contents.
fn refresh_seeds_pass(d: &Daemon<'_>) {
    let _catalog = d.core.admit();
    let Ok(ids) = d.sessions.list() else { return };
    for id in ids {
        if d.stopping() || d.core.drain.drain_requested() {
            return;
        }
        if d.sessions.seeds_due(&id).is_ok_and(|v| !v.is_empty()) {
            let _ = d
                .core
                .locks
                .try_session(&id, "reconcile", || d.sessions.refresh_seeds(&id));
        }
    }
}

pub(crate) fn session_of(p: &Params) -> Option<SessionId> {
    match p {
        Params::Checkpoint(p) => Some(p.session.clone()),
        Params::Mark(p) => Some(p.session.clone()),
        Params::Restore(p) => Some(p.session.clone()),
        Params::Files(p) => Some(p.session.clone()),
        Params::DepsPropose(p) => Some(p.session.clone()),
        Params::Assign(p) => Some(p.session.clone()),
        Params::Rm(p) => Some(p.session.clone()),
        Params::Add(p) => Some(p.session.clone()),
        Params::ResolveMove(p) => Some(p.session.clone()),
        Params::PortsEnsure(p) => Some(p.session.clone()),
        Params::PortsReassign(p) => Some(p.session.clone()),
        Params::ArchiveShow(p) => Some(p.session.clone()),
        Params::HistoryList(p) => Some(p.session.clone()),
        Params::HistoryShow(p) => Some(p.session.clone()),
        Params::HistoryDiff(p) => Some(p.session.clone()),
        Params::SnapshotCreate(p) => Some(p.session.clone()),
        Params::SnapshotList(p) => p.session.clone(),
        Params::Compare(p) => Some(p.parent.clone()),
        Params::Merge(p) => Some(p.into.clone()),
        Params::MemoryResolve(p) => Some(p.session.clone()),
        _ => None,
    }
}

pub(crate) fn repo_of(p: &Params) -> Option<RepoName> {
    fn only(repos: &[RepoName]) -> Option<&RepoName> {
        match repos {
            [repo] => Some(repo),
            _ => None,
        }
    }
    fn one_repo(group: &strata_types::ReleaseGroup) -> Option<&RepoName> {
        let first = group.batches.first().map(|b| &b.repo);
        first.filter(|repo| group.batches.iter().all(|b| &b.repo == *repo))
    }
    let repo = match p {
        Params::New(p) => only(&p.repos),
        Params::Add(p) => only(&p.repos),
        Params::Sync(p) => only(&p.repos),
        Params::Checkpoint(p) => Some(&p.repo),
        Params::Restore(p) => Some(&p.repo),
        Params::DepsPropose(p) => Some(&p.repo),
        Params::Publish(p) => one_repo(&p.group),
        Params::PublishPrepare(p) => one_repo(&p.group),
        Params::Push(p) => Some(&p.repo),
        Params::Gc(p) => p.repo.as_ref(),
        Params::ResolveMove(p) => Some(&p.repo),
        Params::ChainResolve(p) => Some(&p.repo),
        Params::ConfigRelax(p) => Some(&p.repo),
        Params::PortsEnsure(p) => Some(&p.repo),
        Params::PortsReassign(p) => Some(&p.repo),
        Params::ArchiveList(p) => p.repo.as_ref(),
        Params::HistoryList(p) => p.repo.as_ref(),
        _ => None,
    };
    repo.cloned()
}

fn memory_limit() -> StrataError {
    StrataError::new(Code::TooLarge, "project memory read limit exceeded")
        .with_detail(json!({"reason":"memory_read_limit"}))
}

/// Reduce each verified edition before looking at the next one. No note,
/// private evidence or diagnostic text crosses the socket.
fn memory_edition(core: &Core, name: &RepoName, binding: &crate::memory::Binding) -> Result<Value> {
    let Some(edition) = crate::memory::vault::read(core, name, binding)? else {
        return Ok(json!({"state":"empty", "entries":0, "bytes":0}));
    };
    // Edition exposes its canonical bytes, keeping its private entries opaque.
    #[derive(serde::Deserialize)]
    struct Times {
        entries: Vec<Record>,
    }
    #[derive(serde::Deserialize)]
    struct Record {
        order: Order,
    }
    #[derive(serde::Deserialize)]
    struct Order {
        completed_at: SystemTime,
    }
    let corrupt = || {
        StrataError::new(Code::Corrupt, "invalid project memory edition")
            .with_detail(json!({"reason":"memory_manifest"}))
    };
    let Times { entries } = serde_json::from_slice(edition.manifest()).map_err(|_| corrupt())?;
    let at = |record: Option<&Record>| {
        strata_types::serde_rfc3339::format(&record.ok_or_else(corrupt)?.order.completed_at)
            .map_err(|_| corrupt())
    };
    let path = core
        .store
        .root()
        .join("memory/v1/repos")
        .join(binding.key())
        .join("editions")
        .join(edition.revision())
        .join("bundle");
    Ok(json!({
        "state":"ready", "revision":edition.revision(), "path":path,
        "entries":entries.len(), "bytes":edition.bytes(),
        "oldest_at":at(entries.last())?, "newest_at":at(entries.first())?,
    }))
}

fn memory_resolve(core: &Core, p: &crate::rpc::MemoryResolveParams) -> Result<Value> {
    use crate::memory::retention::{MAX_BYTES, MAX_ENTRIES};

    let started = std::time::Instant::now();
    let catalog = core.snapshot()?;
    let rows = crate::memory::read(
        core,
        &p.session,
        p.cwd.as_deref(),
        p.repo.as_ref(),
        |name, binding| {
            if started.elapsed() >= crate::MEMORY_READ_BUDGET {
                return Err(memory_limit());
            }
            memory_edition(core, name, binding)
        },
    )?;
    if started.elapsed() >= crate::MEMORY_READ_BUDGET {
        return Err(memory_limit());
    }
    let mut repos = Vec::with_capacity(rows.len());
    for (repo, result) in rows {
        let row = result.flatten().unwrap_or_else(|error| {
            let reason = error
                .detail
                .as_ref()
                .and_then(|d| d["reason"].as_str())
                .filter(|r| crate::rpc::MEMORY_ROW_REASONS.contains(r))
                .unwrap_or("memory_io");
            json!({"state":"unavailable", "reason":reason})
        });
        repos.push(json!({
            "repo":repo, "state":row["state"], "revision":row["revision"], "path":row["path"],
            "entries":row["entries"], "bytes":row["bytes"], "oldest_at":row["oldest_at"],
            "newest_at":row["newest_at"], "max_entries":MAX_ENTRIES, "max_bytes":MAX_BYTES,
            "reason":row["reason"],
        }));
    }
    Ok(json!({"generation":catalog.generation, "source_hash":catalog.hash, "repos":repos}))
}

impl<'d, 'a> Server<'d, 'a> {
    pub fn new(d: &'d Daemon<'a>, trackers: &'d Trackers<'a>) -> Server<'d, 'a> {
        let search = Search::open(&d.core.config, &d.sessions, trackers);
        #[cfg(feature = "test-seams")]
        let search = search.with_fixture_home(
            d.core
                .opts
                .fixture
                .as_ref()
                .expect("validated fixture")
                .home(),
        );
        Server {
            d,
            trackers,
            search,
        }
    }

    pub(crate) fn core(&self) -> &'a Core {
        self.d.core
    }

    pub(crate) fn sessions(&self) -> &strata_session::Sessions<'a> {
        &self.d.sessions
    }

    pub(crate) fn trackers(&self) -> &'d Trackers<'a> {
        self.trackers
    }

    pub(crate) fn upstream_best_effort(&self, id: &SessionId) -> Option<strata_types::Upstream> {
        let read = || -> Result<_> {
            let row = self
                .core()
                .store
                .session(id)?
                .ok_or_else(|| StrataError::new(Code::NoSuchSession, "no session"))?;
            self.core().upstream.session(
                self.core(),
                &row,
                crate::upstream::ReadMode::Full,
                |r, ws, generation| self.trackers.live(id, r, ws, generation, false),
            )
        };
        match catch_unwind(AssertUnwindSafe(read)) {
            Ok(Ok(upstream)) => Some(upstream),
            Ok(Err(e)) => {
                tracing::debug!(session = %id, error = %e, "upstream enrichment omitted");
                None
            }
            Err(_) => {
                tracing::warn!(session = %id, "upstream enrichment panicked; omitted");
                None
            }
        }
    }

    pub(crate) fn sync_session(&self, p: &crate::rpc::SyncParams) -> Result<SessionId> {
        if let Some(selector) = &p.session {
            self.d.sessions.select(selector)
        } else if let Some(cwd) = &p.cwd {
            self.d
                .sessions
                .resolve(cwd)?
                .map(|(s, _)| s)
                .ok_or_else(|| StrataError::new(Code::NoSuchSession, "cwd is not in a session"))
        } else {
            Err(StrataError::new(
                Code::NoSuchSession,
                "sync needs a session or workspace cwd",
            ))
        }
    }

    fn sync_check(&self, p: &crate::rpc::SyncParams) -> Result<Value> {
        let core = self.core();
        let id = self.sync_session(p)?;
        let mut row = core
            .store
            .session(&id)?
            .ok_or_else(|| StrataError::new(Code::NoSuchSession, "no session"))?;
        for repo in &p.repos {
            repo_cfg(core, repo)?;
            if !row.manifest.repos.get(repo).is_some_and(|w| w.tracked) {
                return Err(StrataError::new(
                    Code::InvalidInput,
                    format!("{repo} is not tracked in {id}"),
                )
                .with_detail(json!({ "reason": "not_tracked", "repo": repo })));
            }
        }
        if !p.repos.is_empty() {
            row.manifest.repos.retain(|r, _| p.repos.contains(r));
        }
        let mode = if p.hook {
            crate::upstream::ReadMode::Cached
        } else {
            crate::upstream::ReadMode::Full
        };
        let mut upstream = core
            .upstream
            .session(core, &row, mode, |r, ws, generation| {
                self.trackers.live(&id, r, ws, generation, p.hook)
            })?;
        if p.hook {
            core.upstream.hand_back(core, &id, &mut upstream)?;
        }
        let mut base_warnings = Vec::new();
        let publishable = core.store.fork_of(&id)?.is_none();
        for (repo, u) in &upstream.repos {
            if publishable && u.ahead > 0 && core.store.has_checkpoints(&id, repo)? {
                base_warnings.push(format!(
                    "{repo}: base commits not on origin: publish will refuse until they are pushed"
                ));
            }
        }
        let mut result =
            json!({ "session": id, "upstream": upstream, "base_warnings":base_warnings });
        if let Some(mark) = core.store.mark(&id)? {
            result["mark"] = json_of(&mark);
        }
        Ok(result)
    }

    /// Serve requests admitted at the connection boundary. The fixture observer
    /// sees the same dispatch order and admission guards as the real handlers.
    pub fn serve(
        &self,
        listener: &std::os::unix::net::UnixListener,
        external: &AtomicBool,
        observe: &(dyn Fn(&Request) + Sync),
    ) -> Result<()> {
        self.d.serve_admitted(listener, external, &|req, write| {
            observe(&req);
            self.handle_admitted(req, write)
        })
    }

    /// Direct dispatch without a connection, used by in-process callers.
    pub fn handle(&self, req: Request) -> Reply {
        req.serve(|req| match self.core().drain.admit_request(&req) {
            Ok(write) => self.handle_admitted(req, write),
            Err(error) => {
                self.core().busy.record(
                    req.method.name(),
                    session_of(&req.params).as_ref(),
                    &error,
                );
                Reply::error(&req.id, &error)
            }
        })
    }

    fn handle_admitted(&self, req: Request, write: Option<crate::drain::Write>) -> Reply {
        let core = self.core();
        let came = core.usage.now();
        let name = req.method.name();
        let session = session_of(&req.params);
        let scope = RequestScope::begin(name, session.clone());
        if let Some(write) = write {
            scope.track(write);
        }
        WRITING.with(|w| w.set(false));
        let r = catch_unwind(AssertUnwindSafe(|| {
            let _catalog = core.catalog.enter(|c| c.generation);
            let entered = crate::activity::enter_request(
                core,
                req.method,
                session.clone(),
                Subject::of(&req.params),
            );
            self.dispatch(&req.params)
                .inspect_err(|e| entered.failed(Subject::default(), e))
        }));
        let reply = r.as_ref().ok().and_then(|r| r.as_ref().ok());
        crate::usage::note(self, &req.params, came, reply);
        // Even a failed multi-repo operation may already have changed proposals.
        if matches!(
            req.params,
            Params::Publish(_)
                | Params::PublishPrepare(_)
                | Params::PublishExecute(_)
                | Params::DepsPropose(_)
                | Params::DepsApprove(_)
                | Params::Sync(_)
        ) {
            core.notify.hint_proposals();
        }
        let r = r.map_err(|_| panicked(name));
        WRITING.with(|w| w.set(false));
        if let Ok(Err(e)) = &r {
            core.busy.record(name, session.as_ref(), e);
        }
        let reply = match r {
            Ok(Ok(v)) => Reply::ok(&req.id, v),
            Ok(Err(e)) => {
                let mut reply = Reply::error(&req.id, &e);
                // Keep the diagnostic in detail too: existing RPC clients
                // only retain StrataError on failure, not the reply's data.
                if matches!(req.params, Params::WebhookTest(_))
                    && let Some(data) = e.detail.as_ref().and_then(|d| d.get("diagnostic"))
                {
                    reply.0["data"] = data.clone();
                }
                reply
            }
            Err(Some(e)) => Reply::error(&req.id, &e),
            Err(None) => Reply::rejected(
                &req.id,
                RpcReject::Failed,
                format!("{name} panicked before writing anything"),
            ),
        };
        // Count the encoded envelope (excluding the newline), never a
        // prefix of the tracked set. Like an oversized request, an id too
        // large even for the refusal cannot be echoed.
        if matches!(req.params, Params::MemoryResolve(_))
            && reply.to_line().len() > crate::MAX_FRAME + 1
        {
            let mut refusal = Reply::error(&req.id, &memory_limit());
            if refusal.to_line().len() > crate::MAX_FRAME + 1 {
                refusal.0["id"] = Value::Null;
            }
            return refusal;
        }
        reply
    }

    fn dispatch(&self, p: &Params) -> Result<Value> {
        let core = self.core();
        locks::request_checkouts(published_by(p));
        match p {
            Params::New(p) => self.new_session(p.ticket.as_deref(), &p.repos, p.only, p.agent.clone(), &p.base, p.no_seed_caches),
            Params::Fork(p) => crate::fork::create(self.d, p),
            Params::Compare(p) => crate::compare::compare(self, p),
            Params::Merge(p) => crate::merge::merge(self.d, self.trackers, p),
            Params::MemoryResolve(p) => memory_resolve(core, p),
            Params::Add(p) => {
                core.store.refuse_fork(&p.session, "it has the repos of its snapshot and takes no others")?;
                self.add_repos(&p.session, &p.repos)
            }
            Params::Status(p) if p.summary || p.workspaces => {
                self.status_summary(p.cwd.as_deref(), p.session.as_deref(), p.all, p.chains, p.summary, p.workspaces)
            }
            Params::Status(p) => self.status(p.cwd.as_deref(), p.session.as_deref(), p.all, p.chains),
            Params::Sync(p) => {
                // This branch must stay before fetch, observation, enrollment,
                // queues, write locks and the non-check handler.
                if p.check {
                    return self.sync_check(p);
                }
                if p.hook {
                    return Err(StrataError::new(Code::InvalidInput, "--hook requires --check"));
                }
                let id = self.sync_session(p)?;
                core.store.refuse_fork(&id, "it keeps the base it was made on; for a newer one, sync that session and fork a new snapshot of it, but the forks it has now can then no longer be merged into it")?;
                locks::request_session(id.clone());
                let req = strata_types::SyncRequest {
                    session: id.clone(),
                    caller_cwd: p.cwd.clone(),
                    caller_pids: p.caller_pids.clone(),
                    allow_cwd: p.allow_cwd,
                    allow_cwd_holders: p.allow_cwd_holders,
                    repos: (!p.repos.is_empty()).then(|| p.repos.clone()),
                    check: false,
                    fetch: p.fetch,
                    resolved: p.resolved.clone(),
                    keep: p.keep.clone(),
                    target: p.target.clone(),
                    generation: p.generation,
                    accept_diverged: p.accept_diverged,
                };
                // Status-bar §3.1: its locks name the session it resolved.
                let result = locks::with_subject(Some(id.clone()), || crate::sync_move::run(self.d, req));
                if result.as_ref().is_err_and(|e| e.detail.as_ref().is_some_and(|d| d["reason"] == "caller_cwd")) {
                    return result;
                }
                // Includes repos moved before a later repo returned a conflict.
                let _ = core.locks.with_sessions(std::slice::from_ref(&id), || {
                    if let Some(rec) = core.store.session(&id)? {
                        for repo in rec.manifest.repos.keys() {
                            self.trackers.restart(&id, repo);
                        }
                    }
                    Ok(())
                });
                let mut v = result?;
                if let Value::Object(m) = &mut v
                    && let Some(upstream) = self.upstream_best_effort(&id)
                {
                    m.insert("upstream".into(), json_of(&upstream));
                }
                Ok(v)
            }
            Params::Mark(p) => core.locks.with_sessions(std::slice::from_ref(&p.session), || {
                let by = match &p.agent {
                    Some(agent) => {
                        strata_types::AgentName::try_from(agent.clone()).map_err(|e| {
                            StrataError::new(Code::InvalidInput, e.message)
                                .with_detail(json!({ "reason": "agent" }))
                        })?;
                        strata_types::MarkByKind::Agent
                    }
                    None => strata_types::MarkByKind::Cli,
                };
                strata_types::validate_mark_note(p.note.as_deref())?;
                writing();
                let mark = core.store.set_mark(&p.session, p.state, p.note.as_deref(), by, SystemTime::now())?;
                Ok(json!({ "session": p.session, "mark": mark.map(|m| json_of(&m)).unwrap_or_else(|| json!({"state":"active"})) }))
            }),
            Params::Checkpoint(p) => core.locks.with_sessions(std::slice::from_ref(&p.session), || {
                let ws = workspace(core, &p.session, &p.repo)?;
                let base = base_of(core, &ws.base)?;
                let wref = WorkspaceRef {
                    session: &p.session,
                    repo: &p.repo,
                    root: &ws.path,
                    config: repo_cfg(core, &p.repo)?,
                    git: git_of(core, &p.repo)?,
                    store: &core.store,
                };
                let mut t = self.trackers.take(&p.session, &p.repo, &ws);
                prepare_tool_call(&t.tracker, &p.paths);
                writing();
                let r = strata_overlay::checkpoint(&wref, &base, Some(&mut t.tracker), p.reason.clone());
                self.trackers.put(&p.session, &p.repo, t);
                let c = r?;
                Ok(json!({
                    "checkpoint": json_of(&c.checkpoint),
                    "recorded": c.recorded,
                    "changed": json_of(&c.changed),
                    "warnings": json_of(&c.warnings),
                }))
            }),
            Params::Restore(p) => {
                // new-lock §3.4: no old-tree claim of the session runs meanwhile.
                let _guard = self.d.sessions.old_tree_guard(std::slice::from_ref(&p.session), None);
                core.locks.with_sessions(std::slice::from_ref(&p.session), || {
                let ws = workspace(core, &p.session, &p.repo)?;
                let base = base_of(core, &ws.base)?;
                let target = core.store.checkpoint(&p.session, p.checkpoint)?;
                let target_base = if target.base != ws.base { Some(base_of(core, &target.base)?) } else { None };
                let wref = WorkspaceRef {
                    session: &p.session,
                    repo: &p.repo,
                    root: &ws.path,
                    config: repo_cfg(core, &p.repo)?,
                    git: git_of(core, &p.repo)?,
                    store: &core.store,
                };
                let mut t = self.trackers.take(&p.session, &p.repo, &ws);
                let req = RestoreRequest { target: p.checkpoint, target_base: target_base.as_ref(), paths: p.paths.as_deref(), verify: false };
                writing();
                let r = strata_overlay::restore(&wref, &base, Some(&mut t.tracker), &req);
                self.d.sessions.forget_old_trees(&p.session);
                self.trackers.put(&p.session, &p.repo, t);
                let restored = r?;
                if let Some(e) = &restored.unrecorded {
                    tracing::warn!(session = %p.session, repo = %p.repo, error = %e.message, "restore: which merges are back could not be recorded; the next merge brings what was undone of them again");
                }
                Ok(json_of(&restored))
            })
            }
            Params::Grep(p) => self.grep(&p.pattern, p.session.as_ref(), p.all, p.ignore_case),
            Params::Files(p) => {
                writing(); // Attaching a cold base publishes its search index.
                let cancel = locks::request_cancel();
                let view = self.search.attach_with(&p.session, &p.repo, &cancel)?;
                let r = self.search.files(view.clone(), &p.glob);
                let _ = self.search.detach(view);
                Ok(json!({ "paths": json_of(&r?) }))
            }
            Params::Diff(p) => self.with_publish_ctx(&p.repo, |ctx| {
                writing(); // Projecting an older base can store uncheckpointed blobs.
                let d = strata_publish::diff_between(ctx, p.a.clone(), p.b.clone(), &p.repo)?;
                let both: Vec<Value> = d
                    .both
                    .iter()
                    .map(|(path, r)| match r {
                        Ok(m) => json!({
                            "path": path.as_str(),
                            "merged": m.merged,
                            "hunks": m.hunks.iter().map(|h| json!({
                                "start": h.start, "ours": h.ours, "theirs": h.theirs, "truncated": h.truncated,
                            })).collect::<Vec<_>>(),
                        }),
                        Err(e) => json!({ "path": path.as_str(), "error": json_of(e) }),
                    })
                    .collect();
                Ok(json!({ "only_a": json_of(&d.only_a), "only_b": json_of(&d.only_b), "both": both }))
            }),
            Params::DepsList(p) => deps_list(core, p.repo.as_ref()),
            Params::Publish(p) => self.publish(&p.group, &p.shown, p.plan.as_ref(), &strata_publish::message::Messages { message: p.message.clone(), message_for: p.message_for.clone() }),
            Params::PublishPlan(p) => {
                // Review-2 N2: what `publish` would do with this group, without
                // writing; the cli gates TTY / confirmation on `repos` only.
                let mut messages = strata_publish::message::Messages { message: p.message.clone(), message_for: p.message_for.clone() };
                messages.validate(&p.group)?;
                let (g, landed) = rerun_plan(core, &core.store.publishes_for_sources(&group_sources(&p.group))?, &p.group)?;
                let already = landed_whole(core, &g, &landed);
                let repos: BTreeSet<RepoName> = g.batches.iter().map(|b| b.repo.clone()).collect();
                messages.message_for.retain(|repo, _| repos.contains(repo));
                let subjects = self.publish_preflight(&g, &messages, &already)?;
                Ok(json!({ "repos": repos, "subjects": subjects, "already_published": already }))
            }
            Params::PublishPrepare(p) => {
                let messages = strata_publish::message::Messages { message: p.message.clone(), message_for: p.message_for.clone() };
                crate::strict_plan::prepare(self, &p.group, &messages, p.validate_group, p.memory_run.as_ref())
            }
            Params::PublishExecute(p) => crate::strict_plan::execute(self, &p.plan),
            Params::PublishStatus(p) => crate::strict_plan::status(self, &p.plan),
            Params::Push(p) => self.push(&p.repo, p.shown.as_ref()),
            Params::Assign(p) => {
                core.store.refuse_fork(&p.session, strata_publish::gate::NO_PUBLISH)?;
                let repo = core.store.publish_record(p.group)?.and_then(|r| {
                    r.group.batches.iter().find(|b| b.session == p.session).or(r.group.batches.first()).map(|b| b.repo.clone())
                });
                let run = || {
                    writing();
                    strata_publish::assign(&core.store, p.group, &p.path, p.session.clone())
                };
                // Auto-close §3.2: the assignee's queue place first, so that a
                // close that has read its assignments cannot strand a new one.
                core.locks.with_sessions(std::slice::from_ref(&p.session), || {
                    match repo {
                        Some(repo) => core.locks.with_repo(&repo, run)?,
                        // No such publish: assign names the refusal; nothing to lock.
                        None => run()?,
                    }
                    Ok(json!({}))
                })
            }
            Params::Rm(p) => {
                if p.no_trash && !p.discard {
                    return Err(StrataError::new(Code::InvalidInput, "--no-trash goes with --discard")
                        .with_detail(json!({ "reason": "no_trash_without_discard" })));
                }
                // new-lock §3.4: the old-tree worker's descriptors are closed
                // before the discard preflight scans; held to the request's
                // end, so without an admission deadline.
                let _guard = self.d.sessions.old_tree_guard(std::slice::from_ref(&p.session), None);
                let action = self.d.sessions.discard_action(&p.session)?;
                let token = if p.discard { Some(require_validated(&core.confirmer, action.clone())?) } else { None };
                if token.is_some() {
                    crate::after_confirm(&core.config.paths.root);
                }
                // Review M5: wait out `publishing` (holding nothing), then the
                // queue place, the flag checked again under it.
                crate::resolve::with_queue_not_publishing(core, &p.session, || {
                    if let Some(t) = &token {
                        recheck(t, &action)?;
                    }
                    let before = core.store.session(&p.session).ok().flatten();
                    let (r, mut upstream) =
                        self.remove_session(&p.session, RemoveCall::Agent { discard: p.discard, token });
                    let r = r.map_err(|mut e| {
                        if e.code == Code::Dirty && let Some(upstream) = &upstream
                            && let Some(detail) = e.detail.get_or_insert_with(|| json!({})).as_object_mut() {
                            detail.insert("upstream".into(), json_of(upstream));
                        }
                        e
                    })?;
                    let mut data = json_of(&r);
                    if p.no_trash {
                        // next-gc: the remove is done; its trash entries go to
                        // the purge queue now (reference checks still apply). A
                        // busy gc leaves them in trash for the normal gc.
                        let mut all = r.trash.clone();
                        all.extend(r.orphans.iter().map(|o| o.trash.clone()));
                        data["no_trash"] = match core.store.trash_stage_entries(&all, &trash_refs(core)) {
                            Ok(st) => {
                                core.purger.kick();
                                json!({ "staged": st.staged, "refused": st.refused })
                            }
                            Err(e) => json!({ "staged": 0, "error": json_of(&e) }),
                        };
                    }
                    if let Some(upstream) = &mut upstream {
                        upstream.as_of_rm = Some("before".into());
                        if !p.discard { for repo in upstream.repos.values_mut() { repo.unpublished = Some(false); } }
                        data["upstream"] = json_of(upstream);
                    }
                    let (mut unreferenced, mut expiring) = (Vec::new(), Vec::new());
                    if let Some(before) = before {
                        for (repo, ws) in before.manifest.repos.iter().filter(|(_, w)| w.tracked) {
                            if let Ok(git) = git_of(core, repo)
                                && let Ok(cfg) = repo_cfg(core, repo)
                                && let Ok(Some(main)) = strata_deps::main_tip(cfg, git)
                                && !git.is_ancestor(&ws.head, &main).unwrap_or(true)
                                && let Ok(refs) = git.refs_containing(&ws.head) {
                                if refs.is_empty() {
                                    unreferenced.push(json!({"kind":"base_rev_unreferenced","repo":repo,"oid":ws.head}));
                                }
                                expiring.extend(crate::snapshot::only_keepers(core, repo, &ws.head, &refs));
                            }
                        }
                    }
                    if !unreferenced.is_empty() { data["base_rev_unreferenced"] = json!(unreferenced); }
                    if !expiring.is_empty() { data["base_rev_snapshot_only"] = json!(expiring); }
                    Ok(data)
                })
            }
            Params::Gc(p) => {
                if p.store && p.repo.is_some() {
                    return Err(StrataError::new(Code::InvalidInput, "--store is the whole store; it takes no repo")
                        .with_detail(json!({ "reason": "store_with_repo" })));
                }
                if p.purge_now && (p.store || p.repo.is_some() || p.dry_run) {
                    return Err(StrataError::new(Code::InvalidInput, "--purge-now is the trash step of the plain global gc; it takes no --store, --dry-run or repo")
                        .with_detail(json!({ "reason": "purge_now_scope" })));
                }
                if p.dry_run && !p.store {
                    return Err(StrataError::new(Code::InvalidInput, "--dry-run previews the store-wide gc; add --store")
                        .with_detail(json!({ "reason": "dry_run_without_store" })));
                }
                if p.dry_run {
                    // D33: read-only; nothing is locked, deleted or recorded.
                    let pv = core.store.gc_preview(STORE_GC_KEEP, &trash_refs(core))?;
                    let mut pv = json_of(&pv);
                    // rm-followups R1: the orphans a gc would retire; no
                    // writes and no `enroll`.
                    let orphans: Vec<Value> = self
                        .d
                        .sessions
                        .orphans()?
                        .into_iter()
                        .map(|(session, path)| json!({ "session": session.as_str(), "path": path }))
                        .collect();
                    if let Value::Object(m) = &mut pv {
                        m.insert("orphans".into(), json!(orphans));
                        // next-gc: the queue gc already staged, with the sizes du
                        // has of it (none for the `unmeasured` entries).
                        let q = self.d.du.report(false)["store"]["trash_purge"].clone();
                        m.insert("trash_purge".into(), json!({
                            "entries": q["entries"], "logical": q["logical"],
                            "allocated": q["allocated"], "pending": q["pending"],
                            "unmeasured": q["unmeasured"],
                        }));
                    }
                    return Ok(json!({ "dry_run": true, "preview": pv }));
                }
                let repos: Vec<RepoName> = match &p.repo {
                    Some(r) => vec![r.clone()],
                    None => core.snapshot().expect("operation pinned").config.repos.keys().cloned().collect(),
                };
                for repo in &repos {
                    repo_cfg(core, repo)?;
                }
                if p.guarded {
                    check_gc_outcomes(core)?;
                }
                // rm-followups R1 (ii): before gc_repo, outside every repo
                // lock; per-item failures are warnings.
                writing();
                let sweep = self.d.sessions.sweep_orphans(None);
                for o in &sweep.retired {
                    let (path, trash) = (o.path.display(), o.trash.display());
                    core.warnings.log(&format!("gc orphans: {path} is now {trash}"));
                }
                for w in &sweep.warnings {
                    core.warnings.log(&format!("gc orphans: {}", pass_log::failure(w)));
                }
                let orphans: Vec<Value> =
                    sweep.retired.iter().map(|o| json!({ "path": o.path, "trash": o.trash })).collect();
                let orphan_warnings = json_of(&sweep.warnings);
                let mut done = Vec::new();
                let mut skipped = Vec::new();
                for repo in repos {
                    writing();
                    match pass_log::gc_repo(core, &repo) {
                        Ok(rep) => done.push(json!({ "repo": repo.as_str(), "report": json_of(&rep) })),
                        Err(e) if e.code == Code::Busy => {
                            skipped.push(json!({ "repo": repo.as_str(), "error": json_of(&e) }))
                        }
                        Err(e) => return Err(e),
                    }
                }
                // §5.12: the global gc also empties store/trash (old entries
                // nothing names; store.md §5.11a). A repo-scoped gc does not.
                // D33: `store` runs the store-wide gc instead, whose trash
                // step has the same protection (store.md §5.11 step 5).
                if p.store {
                    writing();
                    // next-gc: the trash step only stages; the purger thread
                    // deletes (no gc lock held for the deletion).
                    let rep = pass_log::logged(core, "gc --store", || {
                        core.store.gc_with_purge(STORE_GC_KEEP, &trash_refs(core), false)
                    })?;
                    core.purger.kick();
                    return Ok(json!({
                        "done": done,
                        "skipped": skipped,
                        "trash": null,
                        "store": json_of(&rep),
                        "orphans": orphans,
                        "orphan_warnings": orphan_warnings,
                    }));
                }
                let trash = if p.repo.is_none() {
                    writing();
                    // next-gc: O(1) renames into store/trash-purge/, then the
                    // purger thread deletes without a repo or gc lock.
                    let st = pass_log::logged(core, "gc trash", || {
                        core.store.trash_stage(&trash_refs(core), p.purge_now)
                    })?;
                    core.purger.kick();
                    Some(json!({
                        "removed": 0,
                        "staged": st.staged,
                        "young": st.young,
                        "refused": st.refused,
                        "stuck": [],
                        "purge": crate::purge::status(core),
                    }))
                } else {
                    None
                };
                Ok(json!({ "done": done, "skipped": skipped, "trash": trash, "orphans": orphans, "orphan_warnings": orphan_warnings }))
            }
            Params::ConfigRelax(p) => {
                writing();
                let shown = p.shown.as_ref().ok_or_else(|| StrataError::new(Code::InvalidInput, "upgrade the CLI: config relax requires shown flags").with_detail(json!({ "reason": "shown_required" })))?;
                core.relax_shown(&p.repo, shown, &|| crate::after_confirm(&core.config.paths.root))?;
                let mut reply = json!({"pins_meta":core.pins.metadata()});
                if let Some(error) = core.pins.audit_error(&p.repo) { reply["warnings"] = json!([{"kind":"audit_write_failed","repo":p.repo,"message":error}]); }
                Ok(reply)
            }
            Params::ConfigReload(_) => Ok(json_of(&core.request_reload(crate::reload::RELOAD_WAIT)?)),
            Params::DaemonStatus(p) => self.d.daemon_status_for(p),
            Params::WebhookEmit(p) => {
                if !p.dry_run {
                    writing();
                }
                crate::notify::webhook_emit(core, p, &|| self.d.stopping())
            }
            Params::WebhookTest(p) => {
                writing();
                crate::notify::webhook_test(core, &p.name, &|| self.d.stopping())
            }
            Params::FlowLock(p) => {
                writing();
                core.flow_locks.command(p)
            }
            Params::FlowLocks(_) => core.flow_locks.list(),
            Params::ArchiveStats(_) => crate::archive::stats(core),
            Params::ArchiveList(p) => crate::archive::list(core, p.limit, p.offset, p.repo.as_ref()),
            Params::ArchiveShow(p) => crate::archive::show(core, &p.session),
            Params::ArchiveRun(p) => {
                writing();
                crate::archive::run_once(core, p.retention_secs, p.max_sessions, p.compact)
            }
            Params::HistoryList(p) => crate::history::list(&core.store, p),
            Params::HistoryShow(p) => crate::history::show(&core.store, p),
            Params::HistoryDiff(p) => crate::history::diff(&core.store, p),
            Params::SnapshotCreate(p) => crate::snapshot::create(self.d, self.trackers, p),
            Params::SnapshotShow(p) => crate::snapshot::show(self.d, &p.snapshot),
            Params::SnapshotList(p) => crate::snapshot::list(core, p),
            Params::SnapshotDrop(p) => crate::snapshot::release(self.d, &p.snapshot),
            Params::Drain(p) => {
                // Read before the drain mutex is taken, never under it.
                let configured = {
                    let _catalog = core.admit();
                    core.configured_repos()
                };
                let (data, exit) = core.drain.command(
                    p,
                    || core.locks.background_holders(),
                    |repo| configured.as_ref().is_none_or(|c| c.contains(repo)),
                )?;
                if exit {
                    self.d.request_stop();
                }
                Ok(data)
            }
            Params::Du(p) => {
                // The checkouts come from the config this call is pinned to.
                if let Some(paths) = core.checkout_paths() {
                    self.d.du.set_checkouts(paths);
                }
                if p.cancel {
                    let cancel = self.d.du.cancel_scan();
                    let mut reply = self.d.du.report(p.refresh);
                    reply["cancel"] = cancel;
                    return Ok(reply);
                }
                Ok(self.d.du.report(p.refresh))
            }
            // design dev-ports §3.1: under the session queue, so serialized
            // with rm's Active→Removing→Removed; the store re-reads the
            // lifecycle inside its write txn.
            Params::PortsEnsure(p) => core.locks.with_sessions(std::slice::from_ref(&p.session), || {
                writing();
                Ok(lease_json(&core.store.ensure_dev_ports_with_policy(&p.session, &p.repo, &core.snapshot()?.dev_ports)?))
            }),
            Params::PortsReassign(p) => core.locks.with_sessions(std::slice::from_ref(&p.session), || {
                writing();
                Ok(lease_json(&core.store.reassign_dev_ports_with_policy(&p.session, &p.repo, p.checked, &core.snapshot()?.dev_ports)?))
            }),
            Params::ResolveMove(p) => {
                let Some(choice) = resolve::move_choice(p.abandon, p.accept) else {
                    return Err(StrataError::new(Code::InvalidInput, "exactly one of abandon and accept")
                        .with_detail(json!({ "reason": "move_choice" })));
                };
                let r = resolve::resolve_move(
                    core,
                    &self.d.sessions,
                    &p.session,
                    &p.repo,
                    choice,
                    &|s, repo, c| self.d.sessions.resolve_failed_move(s, repo, c),
                    &mut || self.trackers.restart(&p.session, &p.repo),
                )?;
                Ok(json_of(&r))
            }
            Params::ChainResolve(p) => {
                let r = resolve::chain_resolve(core, &p.repo, p.choice, p.shown.as_ref(), &mut |tip| {
                    resolve::observe_tip(core, &p.repo, tip)
                })?;
                Ok(json_of(&r))
            }
            Params::DepsPropose(p) => strata_session::cwd::with_move_cwd(
                strata_session::cwd::MoveCwd {
                    allow_cwd: p.allow_cwd,
                    allow_cwd_holders: p.allow_cwd_holders,
                    caller_pids: p.caller_pids.clone(),
                    daemon_pid: Some(std::process::id() as i32),
                },
                || self.deps_propose(&p.session, &p.repo, p.switch),
            ),
            Params::DepsApprove(p) => strata_session::cwd::with_move_cwd(
                strata_session::cwd::MoveCwd {
                    allow_cwd: p.allow_cwd,
                    allow_cwd_holders: p.allow_cwd_holders,
                    caller_pids: p.caller_pids.clone(),
                    daemon_pid: Some(std::process::id() as i32),
                },
                || self.deps_approve(p.proposal, p.sessions.as_deref()),
            ),
        }
    }

    /// §5.7: `new`, then the anchor and the observe retry.
    fn new_session(
        &self,
        ticket: Option<&str>,
        repos: &[RepoName],
        only: bool,
        agent: Option<String>,
        bases: &BTreeMap<RepoName, String>,
        no_seed_caches: bool,
    ) -> Result<Value> {
        // Validate before anything is written: a bad name creates nothing.
        let agent = agent.map(AgentName::try_from).transpose()?;
        let core = self.core();
        writing();
        let t0 = std::time::Instant::now();
        let layout = if only { Layout::Only } else { Layout::Siblings };
        let mut rep = match self.d.sessions.new_with_options(
            ticket,
            repos,
            layout,
            agent.as_ref(),
            bases,
            no_seed_caches,
        ) {
            Ok(r) => r,
            Err(e) => {
                alert_failed_attach(core, repos, &e);
                return Err(e);
            }
        };
        locks::mark_visible();
        self.d
            .du
            .on_new_timed(rep.manifest.id.as_str(), Some(t0.elapsed()));
        let after = core.after_new(&mut rep, &|r, repo| core.observe_new(r, repo));
        for (repo, _) in &after.anchor_unknown {
            core.warnings
                .add(DaemonWarning::AnchorNotAdvanced { repo: repo.clone() });
        }
        Ok(json!({
            "session": json_of(&rep),
            "anchor_unknown": after.anchor_unknown.iter().map(|(r, e)| json!({ "repo": r.as_str(), "error": json_of(e) })).collect::<Vec<_>>(),
        }))
    }

    /// session.md D52: `Sessions::add` under the session's queue, then the
    /// anchor of each added repo, as after `new`.
    fn add_repos(&self, session: &SessionId, repos: &[RepoName]) -> Result<Value> {
        let core = self.core();
        let started = std::cell::Cell::new(false);
        let rep = core
            .locks
            .with_sessions(std::slice::from_ref(session), || {
                started.set(true);
                writing();
                let rep = self.d.sessions.add(session, repos)?;
                if !rep.added.is_empty() {
                    crate::auto_close::clear_daemon_mark(core, session);
                }
                Ok(rep)
            })
            .map_err(|e| {
                // new-lock §4.1 (i): the initial queue take expired before
                // `Sessions::add` started, so a replay is safe.
                if started.get() {
                    e
                } else {
                    certify_retry_safe(e)
                }
            })?;
        let mut anchor_unknown = Vec::new();
        if !rep.added.is_empty() {
            locks::mark_visible();
            self.d.du.on_new(session.as_str());
            for repo in rep.added.keys() {
                if let Err(e) = core.advance_anchor(repo) {
                    anchor_unknown.push(json!({ "repo": repo.as_str(), "error": json_of(&e) }));
                }
                // T4 after add, as after new (the session queue is released).
                if let Err(e) = crate::main_sync::reconcile(core, repo) {
                    tracing::warn!(repo=%repo, error=%e.message, "main-follow after add failed");
                }
            }
        }
        Ok(json!({ "report": json_of(&rep), "anchor_unknown": anchor_unknown }))
    }

    /// The one way a session is removed through the daemon, under its queue
    /// place: du lets go of the session first and stays off it until its figures
    /// are dropped (status-perf D8), the Tracker goes, the remove runs and a
    /// refusal becomes the session's `last_rm`. An agent's call reads `upstream`
    /// here; auto-close has read it already and hands it in, so a close reads it
    /// once. Either way it comes back, because the reply is the caller's.
    pub(crate) fn remove_session(
        &self,
        s: &SessionId,
        call: RemoveCall,
    ) -> (
        Result<strata_session::RemoveReport>,
        Option<strata_types::Upstream>,
    ) {
        let core = self.core();
        let (mut upstream, by, agent) = match call {
            RemoveCall::Agent { discard, token } => (None, None, Some((discard, token))),
            RemoveCall::AutoClose { upstream, by } => (Some(upstream), Some(by), None),
        };
        let removed = self.with_du_hold(std::slice::from_ref(s), || {
            if agent.is_some() {
                upstream = self.upstream_best_effort(s);
            }
            self.trackers.drop_session(s);
            writing();
            let r = match agent {
                Some((discard, token)) => self.d.sessions.remove(s, discard, token),
                None => self.d.sessions.remove_strict(s),
            };
            self.d.sessions.forget_old_trees(s);
            if let Err(e) = &r {
                record_rm_attempt(core, s, e, by.as_ref());
            }
            let r = r?;
            for o in &r.orphans {
                tracing::warn!(path = %o.path.display(), "rm retired a recreated session directory");
            }
            for w in &r.warnings {
                tracing::warn!(session = %s, error = %w.message, "rm orphan sweep");
            }
            self.d.du.on_remove(s.as_str(), &r.trash);
            Ok(r)
        });
        (removed, upstream)
    }

    /// `status{summary:true}` (status-perf C): from the store alone, no
    /// workspace stat, no git, no tree walk. Read only; no queue, no lock.
    fn status_summary(
        &self,
        cwd: Option<&Path>,
        selector: Option<&str>,
        all: bool,
        chains: bool,
        summary: bool,
        workspaces: bool,
    ) -> Result<Value> {
        if !summary {
            return Err(StrataError::new(
                Code::InvalidInput,
                "status: `workspaces` needs `summary`",
            )
            .with_detail(json!({ "reason": "workspaces_without_summary" })));
        }
        if chains {
            return Err(StrataError::new(
                Code::InvalidInput,
                "status: `summary` and `chains` do not go together",
            )
            .with_detail(json!({ "reason": "summary_with_chains" })));
        }
        let core = self.core();
        if !all
            && selector.is_none()
            && let Some(cwd) = cwd
            && let Some(e) =
                strata_session::cwd::stale_in(&core.store, &core.config.paths.root, cwd)?
        {
            return Err(e);
        }
        let sel = if all {
            strata_session::SummarySelect::All
        } else if let Some(s) = selector {
            strata_session::SummarySelect::Session(s)
        } else if let Some(c) = cwd {
            strata_session::SummarySelect::Cwd(c)
        } else {
            strata_session::SummarySelect::All
        };
        let mut v = strata_session::summary(&core.store, &core.config.paths.root, sel, workspaces)?;
        for summary in &mut v {
            if let Some(row) = core.store.session(&summary.id)? {
                summary.behind = core.upstream.behind(core, &row);
                for ws in summary.workspaces.iter_mut().flatten() {
                    if let Some(b) = summary.behind.get(&ws.repo) {
                        ws.behind = b.behind;
                        ws.unchecked = b.unchecked;
                    }
                }
            }
        }
        // rm-followups R3: directories of removed sessions (two read_dirs).
        let left = strata_session::removed_leftovers(&core.store, &core.config.paths.root)?;
        // Only when there are any: the reply stays `{sessions}` otherwise.
        let mut out = json!({ "sessions": json_of(&v) });
        if !left.is_empty() {
            out["leftovers"] = json_of(&left);
        }
        Ok(out)
    }

    /// Read only; no queue, no lock.
    fn status(
        &self,
        cwd: Option<&Path>,
        selector: Option<&str>,
        all: bool,
        with_chains: bool,
    ) -> Result<Value> {
        let core = self.core();
        let sessions = &self.d.sessions;
        if !all
            && selector.is_none()
            && let Some(cwd) = cwd
            && let Some(e) =
                strata_session::cwd::stale_in(&core.store, &core.config.paths.root, cwd)?
        {
            return Err(e);
        }
        let ids: Vec<SessionId> = if all {
            sessions.list()?
        } else if let Some(sel) = selector {
            vec![sessions.select(sel).map_err(|e| {
                strata_session::with_leftover_detail(&core.store, &core.config.paths.root, sel, e)
            })?]
        } else if let Some(cwd) = cwd {
            match sessions.resolve(cwd)? {
                Some((id, _)) => vec![id],
                None => {
                    return Err(StrataError::new(
                        Code::NoSuchSession,
                        format!("{} is in no session's workspace", cwd.display()),
                    )
                    .with_detail(json!({ "path": cwd.to_string_lossy() })));
                }
            }
        } else {
            sessions.list()?
        };
        // A4: the workspaces are read in parallel; the results come back
        // in the serial order, so the first error below is today's.
        let mut out = Vec::new();
        for (id, st) in ids.iter().zip(sessions.status_many(&ids)) {
            let mut st = st?;
            if let Some(upstream) = self.upstream_best_effort(id) {
                for (repo, ws) in &mut st.workspaces {
                    ws.upstream = upstream.repos.get(repo).cloned();
                }
                st.upstream = Some(upstream);
            }
            report_guard_disabled(&core.warnings, &st, &core.config.paths.root);
            let cps: Vec<Value> = core
                .store
                .checkpoints(id, None)?
                .iter()
                .map(|c| {
                    json!({
                        "id": json_of(&c.id),
                        "repo": c.repo.as_str(),
                        "base": json_of(&c.base),
                        "at": c.at.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
                        "reason": json_of(&c.reason),
                        "entries": c.entries,
                    })
                })
                .collect();
            out.push(json!({
                "status": json_of(&st),
                "checkpoints": cps,
                "in_flight": core.locks.in_flight(id),
                "queued": core.locks.queued(id),
            }));
        }
        // Chains only on request (status-perf D2): absent, not `{}`, when
        // not computed.
        // Each repo's chain holds one of the shared `[status] parallel`
        // slots, like a workspace read (A4).
        let chains = if with_chains {
            let mut todo =
                Vec::with_capacity(core.snapshot().expect("operation pinned").gits.len());
            for (repo, git) in &core.snapshot().expect("operation pinned").gits {
                todo.push((repo, git, &repo_cfg(core, repo)?.publish.branch));
            }
            let got =
                sessions.on_status_slots(
                    &todo,
                    |&(_, git, branch)| match strata_deps::publish_chain(git, branch) {
                        Ok(c) => json_of(&c),
                        Err(e) => json!({ "error": json_of(&e) }),
                    },
                );
            let mut chains = serde_json::Map::new();
            for ((repo, _, _), v) in todo.iter().zip(got) {
                let v =
                    v.unwrap_or_else(|| json!({ "error": { "code": "Unknown", "message": "the chain was not read" } }));
                chains.insert(repo.as_str().to_string(), v);
            }
            Some(chains)
        } else {
            None
        };
        let daemon = self.d.daemon_status(false)?;
        let mut reply = json!({
            "sessions": out,
            "leftovers": json_of(&sessions.leftovers()?),
            "warnings": daemon["warnings"].clone(),
            "holds": daemon["holds"].clone(),
        });
        if let Some(chains) = chains {
            reply["chains"] = Value::Object(chains);
        }
        Ok(reply)
    }

    fn grep(
        &self,
        pattern: &str,
        session: Option<&SessionId>,
        all: bool,
        ignore_case: bool,
    ) -> Result<Value> {
        let core = self.core();
        let mut targets: Vec<(SessionId, RepoName)> = Vec::new();
        let ids = match (session, all) {
            (_, true) => self.d.sessions.list()?,
            (Some(s), false) => vec![s.clone()],
            (None, false) => {
                return Err(StrataError::new(
                    Code::InvalidInput,
                    "grep needs a session or all",
                ));
            }
        };
        for id in &ids {
            if let Some(rec) = core.store.session(id)? {
                for repo in rec.manifest.repos.keys() {
                    targets.push((id.clone(), repo.clone()));
                }
            } else if !all {
                return Err(StrataError::new(
                    Code::NoSuchSession,
                    format!("no session {id}"),
                ));
            }
        }
        let opts = GrepOpts {
            case_insensitive: ignore_case,
        };
        let mut hits: Vec<Hit> = Vec::new();
        let mut skipped = Vec::new();
        let cancel = locks::request_cancel();
        for (s, repo) in targets {
            cancel.check()?;
            writing();
            let view = match self.search.attach_with(&s, &repo, &cancel) {
                Ok(v) => v,
                // A stop is never a skipped target.
                Err(e) if all && !cancel.is_cancelled() => {
                    skipped.push(json!({ "session": s.as_str(), "repo": repo.as_str(), "error": json_of(&e) }));
                    continue;
                }
                Err(e) => return Err(e),
            };
            let r = self.search.grep(Which::One(view.clone()), pattern, &opts);
            let _ = self.search.detach(view);
            hits.extend(r?);
        }
        let hits: Vec<Value> = hits
            .iter()
            .map(|h| json!({ "session": h.session.as_str(), "repo": h.repo.as_str(), "path": h.path.as_str(), "line": h.line, "text": h.text }))
            .collect();
        Ok(json!({ "hits": hits, "skipped": skipped }))
    }

    /// deps.md §5.12 propose: drift → build outside the lock → `propose`
    /// under the repo lock; with `switch`, the proposer's own move
    /// (`plan_switch`, no confirmation). No drift: `proposal` is null.
    fn deps_propose(&self, s: &SessionId, repo: &RepoName, switch: bool) -> Result<Value> {
        let core = self.core();
        let ws = workspace(core, s, repo)?;
        let rc = effective_cfg(core, repo)?;
        let git = git_of(core, repo)?;
        let ctx = strata_deps::Ctx {
            store: &core.store,
            paths: &core.config.paths,
            repo,
            cfg: &rc,
            git,
            env: &core.env,
            locks: &core.locks,
        };
        let Some(pinned) = strata_deps::find_set(&core.store, repo, &ws.base.deps)? else {
            return Err(StrataError::new(
                Code::Corrupt,
                format!(
                    "the pinned deps set {} has no record",
                    ws.base.deps.as_str()
                ),
            )
            .with_detail(json!({ "repo": repo.as_str(), "set": ws.base.deps.as_str() })));
        };
        // 1.
        let Some(drift) = strata_deps::drift(&rc, git, &ws.path, &pinned)? else {
            return Ok(json!({ "proposal": null, "drift": null, "switched": null }));
        };
        // 2. Outside the lock: the deps set of the workspace's inputs.
        writing();
        let set = {
            let (_, id) = strata_deps::key_of(&ctx, &ws.path)?;
            let missing = strata_deps::find_set(&core.store, repo, &id)?.is_none();
            let _installing = missing.then(|| strata_session::observe::begin_install(repo));
            strata_deps::build(&ctx, &core.store.base_dir(&ws.base), Some(&ws.path))?
        };
        // 3.
        let p = core.locks.with_repo(repo, || {
            strata_deps::propose(
                &ctx,
                strata_deps::ProposeArgs {
                    origin: strata_deps::ProposalOrigin::Session { session: s.clone() },
                    from: ws.base.deps.clone(),
                    from_inputs: pinned.inputs_hash.clone(),
                    from_head: Some(ws.head.clone()),
                    to: set.id.clone(),
                    to_inputs: set.inputs_hash.clone(),
                    tree: None,
                    head: None,
                },
            )
        })?;
        // 4.
        let switched = if switch {
            let target_tree = match &p.state {
                strata_deps::ProposalState::Pending => {
                    p.tree.clone().unwrap_or_else(|| ws.base.tree.clone())
                }
                _ => ws.base.tree.clone(),
            };
            self.base_for(repo, &target_tree, &p.to)?;
            let repo_id = git.repo_id();
            let r = core.locks.with_sessions(std::slice::from_ref(s), || {
                self.with_du_hold(std::slice::from_ref(s), || {
                    core.locks.with_repo(repo, || {
                        let ws = workspace(core, s, repo)?;
                        let plan = strata_deps::plan_switch(&ctx, p.id, s, &ws)?;
                        let mut out = Vec::new();
                        for step in &plan.steps {
                            out.push(self.apply_step(step, &repo_id, repo, &mut Vec::new(), None));
                        }
                        Ok(out)
                    })
                })
            })?;
            Value::Array(r)
        } else {
            Value::Null
        };
        Ok(json!({ "proposal": json_of(&p), "drift": json_of(&drift), "switched": switched }))
    }

    /// deps.md §5.12 approve: refusal before the prompt, the prompt, the
    /// target outside the lock, then queues → repo lock → plan → moves →
    /// record. A replaced proposal moves nothing and is `NoSuchProposal`
    /// with the replacement in `detail` (cli.md §5: never auto-approved).
    fn deps_approve(
        &self,
        id: strata_types::ProposalId,
        only: Option<&[SessionId]>,
    ) -> Result<Value> {
        let core = self.core();
        // 1.
        let p = strata_deps::get_proposal(&core.store, id)?;
        if p.state != strata_deps::ProposalState::Pending {
            return Err(not_pending(&p, None));
        }
        let repo = p.repo.clone();
        locks::request_repo(repo.clone());
        // 2.
        let action = Action::DepsApprove { proposal: id };
        let token = require_validated(&core.confirmer, action.clone())?;
        let rc = effective_cfg(core, &repo)?;
        let git = git_of(core, &repo)?;
        let ctx = strata_deps::Ctx {
            store: &core.store,
            paths: &core.config.paths,
            repo: &repo,
            cfg: &rc,
            git,
            env: &core.env,
            locks: &core.locks,
        };
        let Some(tree) = p.tree.clone() else {
            return Err(StrataError::new(
                Code::InvalidInput,
                "a pending proposal without a target",
            )
            .with_detail(json!({ "reason": "no_target", "proposal": id.get() })));
        };
        // 3. Outside the lock.
        if strata_deps::find_set(&core.store, &repo, &p.to)?.is_none() {
            let _installing = core.begin_activity(
                crate::activity::Kind::DepsInstall { proposal: Some(id) },
                Some(repo.clone()),
                None,
            );
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = core
                .config
                .paths
                .root
                .join("daemon/approve")
                .join(format!("{}-{stamp}", std::process::id()));
            fs::create_dir_all(&dir).map_err(|e| classify_io_error(&e, IoSide::Write, &dir))?;
            let wt = dir.join(repo.as_str());
            let r = git.export_tree(&tree, &wt).and_then(|_| {
                writing();
                strata_deps::ensure_target(&ctx, id, &wt)
            });
            let _ = fs::remove_dir_all(&dir);
            match r? {
                strata_deps::Target::Ready { .. } => {}
                strata_deps::Target::Replaced {
                    superseded,
                    replacement,
                } => {
                    let now = strata_deps::get_proposal(&core.store, superseded)?;
                    return Err(not_pending(&now, Some(&replacement)));
                }
            }
        }
        self.base_for(&repo, &tree, &p.to)?;
        // 4.
        let mut ids: Vec<SessionId> = core
            .store
            .sessions()?
            .into_iter()
            .filter(|r| {
                r.lifecycle != strata_store::Lifecycle::Removed
                    && r.manifest.repos.contains_key(&repo)
            })
            .map(|r| r.manifest.id)
            .collect();
        let complete = only.is_none();
        if let Some(only) = only {
            for s in only {
                if !ids.contains(s) {
                    return Err(StrataError::new(
                        Code::NoSuchSession,
                        format!("no session {s} on {repo}"),
                    )
                    .with_detail(json!({ "session": s.as_str(), "repo": repo.as_str() })));
                }
            }
            ids = only.to_vec();
        }
        ids.sort();
        ids.dedup();
        let repo_id = git.repo_id();
        // new-lock §3.4: the rollout's moves exclude the old-tree worker.
        let _guard = self.d.sessions.old_tree_guard(&ids, None);
        core.locks.with_sessions(&ids, || {
            self.with_du_hold(&ids, || {
                core.locks.with_repo(&repo, || {
                    // Status-bar §11.2, §12.1: one entry for the whole hold;
                    // its step restarts with each session's move.
                    let rollout = core.begin_activity(
                        crate::activity::Kind::DepsRollout {
                            sessions: ids.len() as u64,
                            done: 0,
                        },
                        Some(repo.clone()),
                        None,
                    );
                    recheck(&token, &action)?;
                    let cur = strata_deps::get_proposal(&core.store, id)?;
                    if cur.state != strata_deps::ProposalState::Pending {
                        return Err(not_pending(&cur, None));
                    }
                    // 5.
                    let mut list = Vec::new();
                    for s in &ids {
                        list.push((s.clone(), workspace(core, s, &repo)?));
                    }
                    let plan = strata_deps::plan_rollout(&ctx, id, &list, complete)?;
                    // 6.
                    writing();
                    let mut moved = Vec::new();
                    let results: Vec<Value> = plan
                        .steps
                        .iter()
                        .map(|st| self.apply_step(st, &repo_id, &repo, &mut moved, Some(&rollout)))
                        .collect();
                    // 7.
                    let after = strata_deps::record_rollout(&core.store, &plan, &moved)?;
                    Ok(json!({ "results": results, "proposal": json_of(&after) }))
                })
            })
        })
    }

    /// status-perf D8: run `f` with du held off `sessions` (their running
    /// scans cancelled, waited for up to [`crate::du::HOLD_WAIT`]). Taken
    /// inside the session queue and before the repo lock.
    fn with_du_hold<T>(&self, sessions: &[SessionId], f: impl FnOnce() -> Result<T>) -> Result<T> {
        let ids: Vec<&str> = sessions.iter().map(SessionId::as_str).collect();
        let _hold = self.d.du.hold_sessions(&ids, crate::du::HOLD_WAIT)?;
        f()
    }

    /// One rollout step: a move (`moved`) or a per-entry skip; a failed
    /// move is a skip with its code, never the whole call's failure.
    /// `rollout` is `deps approve`'s activity, told of each step.
    fn apply_step(
        &self,
        step: &strata_deps::RolloutStep,
        repo_id: &strata_types::RepoId,
        repo: &RepoName,
        moved: &mut Vec<SessionId>,
        rollout: Option<&crate::activity::ActivityGuard>,
    ) -> Value {
        if let (Some(r), strata_deps::RolloutStep::Move { session, .. }) = (rollout, step) {
            r.rollout_move(session);
        }
        let v = match step {
            strata_deps::RolloutStep::Move {
                session,
                new_base,
                head,
            } => {
                match self.d.sessions.move_workspace_checked(
                    session,
                    repo_id,
                    new_base.clone(),
                    head.clone(),
                    true,
                ) {
                    Ok(r) => {
                        moved.push(session.clone());
                        self.trackers.restart(session, repo);
                        json!({ "session": session.as_str(), "kind": "moved", "report": json_of(&r) })
                    }
                    Err(e) => json!({
                        "session": session.as_str(), "kind": "skipped", "code": e.code.as_str(),
                        "message": e.message,
                        "detail": e.detail.clone().unwrap_or_else(|| json!({ "message": e.message })),
                    }),
                }
            }
            strata_deps::RolloutStep::Skip { session, reason } => {
                let code = match reason {
                    strata_deps::SkipReason::OpenFiles { .. } => Some(Code::OpenFiles),
                    strata_deps::SkipReason::Drift { .. } => Some(Code::Drift),
                    strata_deps::SkipReason::Error { error } => Some(error.code),
                    _ => None,
                };
                let mut v = json!({ "session": session.as_str(), "kind": "skipped", "detail": json_of(reason) });
                if let Some(c) = code {
                    v["code"] = json!(c.as_str());
                }
                v
            }
        };
        if let Some(r) = rollout {
            r.rollout_done();
        }
        v
    }

    /// `ensure_base_for` outside the locks; a plain lock `Busy` (no
    /// reason) is asked again, as publish's `base_for` does.
    fn base_for(
        &self,
        repo: &RepoName,
        tree: &strata_types::TreeOid,
        deps: &strata_types::DepsSetId,
    ) -> Result<BaseGen> {
        loop {
            match self.d.sessions.ensure_base_for(repo, tree, deps) {
                Err(e)
                    if e.code == Code::Busy
                        && e.detail.as_ref().and_then(|d| d.get("reason")).is_none() =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                r => return r,
            }
        }
    }

    pub(crate) fn with_publish_ctx<T>(
        &self,
        repo: &RepoName,
        f: impl FnOnce(&strata_publish::Ctx) -> Result<T>,
    ) -> Result<T> {
        self.with_ctx(self.core().snapshot()?, repo, None, f)
    }

    /// [`Self::with_publish_ctx`] to pin or check a strict plan: `f` publishes
    /// nothing, and its activity says so.
    pub(crate) fn with_verify_ctx<T>(
        &self,
        repo: &RepoName,
        f: impl FnOnce(&strata_publish::Ctx) -> Result<T>,
    ) -> Result<T> {
        self.with_plan_ctx(self.core().snapshot()?, repo, f)
    }

    /// Reuse the exact catalog that supplies a candidate's Git handle when
    /// offering an observation. No further catalog lookup after recording.
    pub(crate) fn with_plan_ctx<T>(
        &self,
        catalog: &crate::catalog::Catalog,
        repo: &RepoName,
        f: impl FnOnce(&strata_publish::Ctx) -> Result<T>,
    ) -> Result<T> {
        self.with_ctx(catalog, repo, Some(crate::activity::VERIFY), f)
    }

    fn with_ctx<T>(
        &self,
        catalog: &crate::catalog::Catalog,
        repo: &RepoName,
        step: Option<&'static str>,
        f: impl FnOnce(&strata_publish::Ctx) -> Result<T>,
    ) -> Result<T> {
        let core = self.core();
        let rc = effective_cfg(core, repo)?;
        let git = catalog_git(catalog, repo)?;
        let deps = strata_deps::Ctx {
            store: &core.store,
            paths: &core.config.paths,
            repo,
            cfg: &rc,
            git,
            env: &core.env,
            locks: &core.locks,
        };
        let locks = PublishLocksDu {
            locks: &core.locks,
            du: &self.d.du,
            pins: core,
            repo,
            step,
        };
        let ctx = strata_publish::Ctx {
            store: &core.store,
            git,
            cfg: &rc,
            repo,
            deps: &deps,
            locks: &locks,
            sessions: &self.d.sessions,
        };
        f(&ctx)
    }

    /// `publish::publish` once per repo of the group, in name order. The
    /// confirmation (when the pinned flags ask for one and the publish
    /// pushes) is redeemed before; publish takes its own locks. Review H2:
    /// a confirmed repo's publish is bound to the chain top the cli showed
    /// (`shown`), checked under the repo lock before staging.
    ///
    /// Review H4 (kept by design; daemon.md D15, D22): an agent re-runs the
    /// same publish after fixing a `Conflict`. Selectors whose current
    /// content is exactly what this session already landed are dropped
    /// before anything is called (`rerun_paths`, review-2 N1: per selector,
    /// by content); a repo all of whose batches are dropped, or whose publish is
    /// `NoCommit` over batches all published before, is reported in
    /// `already_published` and gets no second commit or push. Every error
    /// carries `detail.repo` (the repo that stopped) and, when an earlier
    /// repo of this call landed, `detail.published_before`. Review M4: an
    /// error after this repo's commit was written (`detail.commit`) also
    /// carries `detail.landed`, a `published` entry for it whose `push` is
    /// what is known of the push (`Unknown`, `Refused`, or null: not sent).
    ///
    /// Review-3 T1: `plan` (sent by the cli) is the guarded repos its TTY
    /// gate covered. The publish plan is recomputed here; a repo that now
    /// needs a confirmation but was not planned (the history changed between
    /// `publish_plan` and `publish`) is refused before anything is asked or
    /// written: `NotConfirmed`, reason `plan_changed`. Re-running the command
    /// plans it again (and gates it on a TTY). Review-4 F2: this check (and
    /// its config read) runs before the loop but its errors get the same
    /// decoration as the loop's (`repo`, `already_published`).
    fn publish(
        &self,
        group: &strata_types::ReleaseGroup,
        shown: &BTreeMap<RepoName, Option<CommitOid>>,
        plan: Option<&BTreeSet<RepoName>>,
        messages: &strata_publish::message::Messages,
    ) -> Result<Value> {
        messages.validate(group)?;
        let requested_group = group;
        let requested_messages = messages;
        let core = self.core();
        let upstream_sessions: BTreeSet<_> =
            group.batches.iter().map(|b| b.session.clone()).collect();
        let baselines = crate::auto_close::baselines(core, &upstream_sessions);
        let rows = core.store.publishes_for_sources(&group_sources(group))?;
        let (group, landed) = rerun_plan(core, &rows, group)?;
        let mut already = landed_whole(core, &group, &landed);
        let repos: BTreeSet<RepoName> = group.batches.iter().map(|b| b.repo.clone()).collect();
        // Membership belongs to the original request. A retry may have already
        // landed a repo, whose valid override must not reach the smaller group.
        let mut messages = messages.clone();
        messages.message_for.retain(|repo, _| repos.contains(repo));
        if let Some(plan) = plan {
            for repo in &repos {
                let pinned = core.pinned(repo).map_err(|e| {
                    self.decorate_publish_error(e, repo, Vec::new(), already.clone())
                })?;
                if pinned.push && needs_confirm(&pinned) && !plan.contains(repo) {
                    let e = StrataError::new(
                        Code::NotConfirmed,
                        format!(
                            "{repo} now needs a confirmation that this publish did not plan (the publish history changed since the plan); \
                             nothing was written, run the command again"
                        ),
                    )
                    .with_detail(json!({
                        "reason": "plan_changed",
                        "repo": repo.as_str(),
                        "planned": plan.iter().map(RepoName::as_str).collect::<Vec<_>>(),
                    }));
                    return Err(self.decorate_publish_error(e, repo, Vec::new(), already));
                }
            }
        }
        // Check every repo before any Touch ID prompt or per-repo publish.
        self.publish_preflight(&group, &messages, &already)?;
        let mut done: Vec<Value> = Vec::new();
        for repo in repos {
            // Review-2 N6: every error of this repo's body (config, the
            // confirmation, the publish) goes through the decoration below,
            // so what landed before it stays in the envelope.
            let r = (|| {
                let token = self.confirm_push(&repo)?;
                writing();
                let bound = token.as_ref().map(|_| shown.get(&repo).cloned().flatten());
                self.with_publish_ctx(&repo, |ctx| {
                    strata_publish::publish_with_messages(
                        ctx,
                        &group,
                        token,
                        bound.clone(),
                        &messages,
                    )
                })
            })();
            match r {
                Ok(p) => done.push(published_json(&repo, &p)),
                Err(e)
                    if e.code == Code::NoCommit
                        && let Some(v) = landed_in(core, &group, &landed, &repo) =>
                {
                    already.push(v);
                }
                Err(e) => {
                    let e = strata_publish::gate::with_rerun_command(
                        e,
                        requested_group,
                        requested_messages,
                    );
                    return Err(self.decorate_publish_error(e, &repo, done, already));
                }
            }
        }
        Ok(self.published_reply(&crate::auto_close::PublishCall {
            group: requested_group,
            baselines: &baselines,
            published: &done,
            already: &already,
        }))
    }

    /// The approval that `repo`'s push needs, asked for now; `None`: it needs
    /// none.
    pub(crate) fn confirm_push(&self, repo: &RepoName) -> Result<Option<ConfirmToken>> {
        let core = self.core();
        let pinned = core.pinned(repo)?;
        let branch = repo_cfg(core, repo)?.publish.branch.clone();
        if !(pinned.push && needs_confirm(&pinned)) {
            return Ok(None);
        }
        // Review P1-15: the approval names origin's push URL read now;
        // publish checks it again under the repo lock.
        let url = git_of(core, repo)?.push_url(resolve::SCENE_REMOTE)?;
        let repo = repo.clone();
        let action = Action::PushDeploy { repo, branch, url };
        let token = require_validated(&core.confirmer, action)?;
        crate::after_confirm(&core.config.paths.root);
        Ok(Some(token))
    }

    /// The reply of a publish that ran to its end: what it did, then the
    /// auto-close of its sessions. Every publish of the call has finished its
    /// post-publish rebase here, and this request holds no queue and no repo
    /// lock.
    pub(crate) fn published_reply(&self, call: &crate::auto_close::PublishCall<'_>) -> Value {
        let fields = crate::auto_close::after_publish(self, call);
        let upstream: BTreeMap<_, _> = call
            .baselines
            .keys()
            .filter_map(|s| match fields.before.get(s) {
                // Closed: the read taken before teardown, or nothing at all.
                Some(before) => before.clone().map(|u| (s, u)),
                None => self.upstream_best_effort(s).map(|u| (s, u)),
            })
            .collect();
        let mut data = json!({ "published": call.published, "already_published": call.already });
        if !upstream.is_empty() {
            data["upstream"] = json_of(&upstream);
        }
        fields.apply(&mut data);
        data
    }

    fn publish_preflight(
        &self,
        group: &strata_types::ReleaseGroup,
        messages: &strata_publish::message::Messages,
        already: &[Value],
    ) -> Result<Value> {
        let write = locks::retain_request_write().expect("publish and publish_plan hold admission");
        let mut subjects = serde_json::Map::new();
        let repos: BTreeSet<_> = group.batches.iter().map(|b| b.repo.clone()).collect();
        for repo in repos {
            // Never queue a plan behind a writer, except a catch-up move,
            // which gives way to it. A cold/stale ref cache may be filled
            // under that lock; no publish/session state moves.
            let preview = self.with_publish_ctx(&repo, |ctx| {
                match strata_publish::gate::check_cached(ctx, group, messages) {
                    Err(e) if strata_publish::gate::needs_refresh(&e) => {
                        let core = self.core();
                        write.check_ref_refresh()?;
                        // The group may be of several: the row has this one
                        // for as long as it is refreshed.
                        let named = write.subject().and_then(|about| about.repo);
                        write.set_repo(Some(repo.clone()));
                        let refreshed = core.locks.try_repo_yielded(&repo, "publish_plan", || {
                            writing();
                            strata_publish::gate::refresh_refs(ctx)?;
                            strata_publish::gate::check_cached(ctx, group, messages)
                        });
                        write.set_repo(named);
                        refreshed?;
                    }
                    result => result?,
                }
                let chosen = strata_publish::message::choose(ctx, group, messages)?;
                Ok(json!({"subject":if chosen.source == strata_publish::message::Source::Legacy { format!("strata publish <assigned id> ({repo})") } else {chosen.subject(group.id, &repo)}, "message_source":chosen.source}))
            }).map_err(|e| self.decorate_publish_error(e, &repo, Vec::new(), already.to_vec()))?;
            subjects.insert(repo.to_string(), preview);
        }
        Ok(Value::Object(subjects))
    }

    /// The common decoration of a `publish` error (review-2 N6, M4;
    /// review-4 F2): `detail.repo` (the repo that stopped, unless set),
    /// `detail.landed` after a written commit, `published_before` (the
    /// repos of this call that landed) and `already_published` (the repos
    /// skipped as already landed). An `Unknown` may have left its staging
    /// directory, which is reported.
    pub(crate) fn decorate_publish_error(
        &self,
        mut e: StrataError,
        repo: &RepoName,
        done: Vec<Value>,
        already: Vec<Value>,
    ) -> StrataError {
        if e.code == Code::Unknown {
            self.core().report_left_staging();
        }
        let d = e.detail.get_or_insert_with(|| json!({}));
        if d.is_object() {
            if d.get("repo").is_none() {
                d["repo"] = json!(repo.as_str());
            }
            if let Some(c) = d.get("commit").filter(|c| c.is_string()).cloned() {
                d["landed"] = landed_after_commit(repo, c, d);
            }
            if !done.is_empty() {
                d["published_before"] = Value::Array(done);
            }
            if !already.is_empty() {
                d["already_published"] = Value::Array(already);
            }
        }
        e
    }

    /// §5.5 push: the chain tip is checked under the repo lock against the
    /// one the cli showed the human (review H2: `shown`, not a read of the
    /// daemon's own); a different tip is `NotConfirmed` (`chain_moved`).
    fn push(&self, repo: &RepoName, shown: Option<&CommitOid>) -> Result<Value> {
        let core = self.core();
        let rc = effective_cfg(core, repo)?;
        let git = git_of(core, repo)?;
        let branch = rc.publish.branch.clone();
        let before = shown.cloned();
        let confirm = needs_confirm(&core.pinned(repo)?);
        // Review P1-15: the approval names origin's push URL read before the
        // prompt; under the lock it must still be that URL (`remote_changed`)
        // and the push goes to exactly it.
        let url = if confirm {
            git.push_url(resolve::SCENE_REMOTE)?
        } else {
            String::new()
        };
        let action = Action::PushDeploy {
            repo: repo.clone(),
            branch: branch.clone(),
            url: url.clone(),
        };
        let token = if confirm {
            Some(require_validated(&core.confirmer, action.clone())?)
        } else {
            None
        };
        if token.is_some() {
            crate::after_confirm(&core.config.paths.root);
        }
        // Publish.md D2a: a repo that needs no confirmation fetches first
        // and replays a Diverged chain onto origin before its one push.
        if token.is_none() && !rc.needs_human_confirm() {
            return self.push_headless(repo, &rc, git);
        }
        let (pushed, tip) = core.locks.with_repo(repo, || {
            // Status-bar §11.2: `push` while it holds the repo lock.
            let _pushing =
                core.begin_activity(crate::activity::Kind::Push, Some(repo.clone()), None);
            if let Some(t) = &token {
                recheck(t, &action)?;
            }
            let chain = strata_deps::publish_chain(git, &branch)?;
            let tip = chain.as_ref().and_then(|c| c.top.clone());
            if token.is_some() && tip != before {
                return Err(StrataError::new(
                    Code::NotConfirmed,
                    "the publish chain moved after the confirmation",
                )
                .with_detail(json!({
                    "reason": "chain_moved",
                    "confirmed": before.as_ref().map(|c| c.as_str()),
                    "now": tip.as_ref().map(|c| c.as_str()),
                })));
            }
            let Some(tip) = tip else {
                core.reconcile_unknown_from_tracking_locked(git, repo, &branch);
                return Err(StrataError::new(
                    Code::NoCommit,
                    format!("the publish chain of {repo} has no commit to push"),
                )
                .with_detail(json!({ "repo": repo.as_str() })));
            };
            // Review M6: the scene is kept (and reported) when the outcome
            // is unknown; see `resolve::with_staging`.
            let uncertain = |r: &Result<strata_types::PushOutcome>| {
                r.as_ref().is_err_and(|e| e.code == Code::Unknown)
            };
            // Review-3 R4: the destination is read before the push.
            let dest = resolve::push_dest(git);
            if token.is_some() {
                resolve::check_approved_url(&url, dest.as_ref())?;
            }
            if let Some(chain) = chain.filter(|c| c.state == strata_deps::ChainState::Equal) {
                core.reconcile_unknown_from_tracking_locked(git, repo, &branch);
                return Err(strata_publish::push::already_at_origin(&chain));
            }
            let r = resolve::with_staging(
                core,
                git,
                repo,
                &branch,
                &tip,
                dest.as_ref(),
                uncertain,
                |wt| {
                    writing();
                    strata_publish::push_to(
                        git,
                        &rc,
                        repo,
                        wt,
                        token,
                        dest.as_ref().map(resolve::PushDest::url),
                    )
                },
            );
            if matches!(r, Ok(strata_types::PushOutcome::Pushed)) {
                resolve::settle_push_scenes(core, git, repo, &branch, &tip, dest.as_ref());
                core.reconcile_unknown_locked(git, repo, &branch, &tip);
            } else if r.as_ref().is_err_and(|e| e.code == Code::NoCommit) {
                core.reconcile_unknown_from_tracking_locked(git, repo, &branch);
            }
            Ok((r?, tip))
        })?;
        let mut data = json!({ "push": json_of(&pushed), "commit": tip.as_str() });
        // Outside the repo lock: the close's unpin takes it, and a request that
        // already holds it would wait for itself.
        if let Some(fields) = crate::auto_close::after_push(self, repo) {
            fields.apply(&mut data);
        }
        Ok(data)
    }
}

impl Server<'_, '_> {
    /// `push` of a repo that needs no confirmation (publish.md D2a): see
    /// `resolve::push_replaying`. After the lock, when the chain was
    /// replayed, every live session whose workspace head is one of the
    /// replayed commits is rebased onto that commit's copy (as publish
    /// rebases its sessions, §5.8), then `main` is observed if it moved.
    /// A rebase or observe failure is a warning; the push result stands.
    fn push_headless(&self, repo: &RepoName, rc: &RepoConfig, git: &Git) -> Result<Value> {
        let core = self.core();
        // publish.md D21: the check siblings a replay's checks need, prepared
        // before this repo's lock (each under its own); `Busy` / `Unknown`
        // stop the push, a named miss is refused only if a replay needs it.
        let prep = if strata_publish::siblings::needed(rc) {
            self.with_publish_ctx(repo, |ctx| strata_publish::siblings::prepare(ctx, None))?
        } else {
            strata_publish::siblings::Prepared::default()
        };
        let mut tips = (None, None);
        let mut replayed: Option<resolve::Replayed> = None;
        let r = core.locks.with_repo(repo, || {
            // Status-bar §11.2, §12.12: `push` while it holds the repo lock.
            let _pushing =
                core.begin_activity(crate::activity::Kind::Push, Some(repo.clone()), None);
            tips.0 = strata_deps::main_tip(rc, git).ok().flatten();
            let r = resolve::push_replaying(core, git, rc, repo, &prep, &mut replayed);
            tips.1 = strata_deps::main_tip(rc, git).ok().flatten();
            r
        });
        let mut rebases = Vec::new();
        let mut warnings: Vec<Value> = prep
            .warnings
            .iter()
            .map(|w| {
                json!({
                    "kind": "ObserveFailed",
                    "repo": w.detail.get("repo").cloned().unwrap_or(Value::Null),
                    "code": w.detail.get("code").cloned().unwrap_or(Value::Null),
                    "message": w.detail.get("message").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        if let Some(rp) = &replayed {
            self.rebase_replayed(repo, rp, &mut rebases, &mut warnings);
        }
        if let Some(after) = tips.1.clone()
            && let Some(e) =
                crate::fetch_after::observe_if_moved(tips.0.as_ref(), Some(&after), &mut || {
                    resolve::observe_tip(core, repo, &after)
                })
        {
            warnings.push(json!({ "kind": "ObserveFailed", "repo": repo.as_str(), "code": e.code.as_str(), "message": e.message }));
        }
        if let Err(e) = crate::main_sync::reconcile(core, repo) {
            tracing::warn!(repo=%repo, error=%e.message, "main-follow after push failed");
        }
        let replay = replayed.as_ref().map(resolve::Replayed::json);
        match r {
            Ok(tip) => {
                let mut data = json!({
                    "push": json_of(&strata_types::PushOutcome::Pushed),
                    "commit": tip.as_str(),
                    "replayed": replay,
                    "rebases": rebases,
                    "warnings": warnings,
                });
                if let Some(fields) = crate::auto_close::after_push(self, repo) {
                    fields.apply(&mut data);
                }
                Ok(data)
            }
            Err(mut e) => {
                if let Some(rp) = replay {
                    let d = e.detail.get_or_insert_with(|| json!({}));
                    if let Some(m) = d.as_object_mut() {
                        m.insert("replayed".into(), rp);
                        m.insert("rebases".into(), Value::Array(rebases));
                        m.insert("warnings".into(), Value::Array(warnings));
                    }
                }
                Err(e)
            }
        }
    }

    /// rm-followups §1.6 (c): T1 for a replay attempts each row that it gave
    /// one of the copies as committed target; a session with no such row is
    /// not attempted.
    fn rebase_replayed(
        &self,
        repo: &RepoName,
        rp: &resolve::Replayed,
        rebases: &mut Vec<Value>,
        warnings: &mut Vec<Value>,
    ) {
        let core = self.core();
        let rows = match core.store.rebase_pending(None) {
            Ok(r) => r,
            Err(e) => {
                warnings.push(json!({ "kind": "RebaseFailed", "repo": repo.as_str(), "code": e.code.as_str(), "message": e.message }));
                return;
            }
        };
        let replayed = |r: &RebasePending| r.repo == *repo && r.source == PendingSource::Replay;
        for row in rows.into_iter().filter(replayed) {
            let Some(copy) = row
                .head
                .as_deref()
                .and_then(|h| rp.map.iter().find(|(_, n)| n.as_str() == h))
            else {
                continue;
            };
            let (from, to) = (copy.0.clone(), copy.1.clone());
            let s = row.session.clone();
            let r = self.with_publish_ctx(repo, |ctx| {
                strata_publish::pending::attempt(ctx, &row, strata_publish::MovePolicy::Auto)
            });
            match r {
                Ok(Some(report)) => rebases.push(json!({ "session": s.as_str(), "from": from.as_str(), "to": to.as_str(), "report": json_of(&report) })),
                Ok(None) => {}
                Err(e) => warnings.push(json!({
                    "kind": "RebaseFailed", "repo": repo.as_str(), "session": s.as_str(), "code": e.code.as_str(), "message": e.message,
                })),
            }
        }
    }
}

/// Review M4: the `published` entry of a repo whose publish failed after
/// its commit: `push` and `checks_ran` as the error's detail states them
/// (review-2 N3), else `push` from the error's `kind` (`Unknown` →
/// `Unknown`, `PushRefused` → `Refused(message)`) or null [实现时补的决定].
fn landed_after_commit(repo: &RepoName, commit: Value, d: &Value) -> Value {
    // Review-2 N3: publish now states `push` (including `Pushed`) and
    // `checks_ran` on every error after the commit; the `kind` reading is
    // the fallback for errors that do not.
    let push = match (d.get("push"), d.get("kind").and_then(Value::as_str)) {
        (Some(p), _) => p.clone(),
        (None, Some("Unknown")) => json!({ "kind": "Unknown" }),
        (None, Some("PushRefused")) => {
            json!({ "kind": "Refused", "message": d.get("message").cloned().unwrap_or(json!("")) })
        }
        _ => Value::Null,
    };
    let checks = d.get("checks_ran").cloned().unwrap_or(Value::Null);
    // deps-drift §2.5: what the checks used travels with the landed result.
    let warnings: Vec<Value> = d
        .get("deps_warning")
        .filter(|w| !w.is_null())
        .cloned()
        .into_iter()
        .collect();
    json!({ "repo": repo.as_str(),
        "message_source": d.get("message_source"), "commit": commit, "checks_ran": checks, "push": push, "warnings": warnings, "rebases": [] })
}

/// One `published` entry.
pub(crate) fn published_json(repo: &RepoName, p: &strata_publish::Published) -> Value {
    let rebases = p
        .rebases
        .iter()
        .map(|(s, r)| json!({ "session": s.as_str(), "report": json_of(r) }));
    json!({
        "repo": repo.as_str(),
        "id": p.id,
        "message_source": p.message_source,
        "commit": p.commit.as_str(),
        "checks_ran": p.checks_ran,
        "push": json_of(&p.push),
        "warnings": json_of(&p.warnings),
        "rebases": rebases.collect::<Vec<_>>(),
    })
}

/// A selector whose content has landed, with its `already_published` entry.
type LandedSelector = (RepoPath, Value);

/// The checkouts that a request publishes. The checkpoint that the cli takes of
/// each before it publishes them counts too.
pub(crate) fn published_by(p: &Params) -> Vec<(SessionId, RepoName)> {
    match p {
        Params::Checkpoint(p) if p.reason == CheckpointReason::BeforePublish => {
            vec![(p.session.clone(), p.repo.clone())]
        }
        Params::Publish(p) => group_sources(&p.group),
        Params::PublishPlan(p) => group_sources(&p.group),
        Params::PublishPrepare(p) => group_sources(&p.group),
        _ => Vec::new(),
    }
}

/// Review-2 N1/N2: the group as `publish` will run it: each batch with the
/// selectors whose content already landed dropped (`rerun_paths`), batches
/// left with nothing removed, and the `already_published` entries of the
/// repos none of whose batches remain. Read-only; `publish` and
/// `publish_plan` share it, so the cli's TTY gate sees the same repos the
/// publish will confirm.
pub(crate) fn group_sources(group: &strata_types::ReleaseGroup) -> Vec<(SessionId, RepoName)> {
    let unique: BTreeSet<(SessionId, RepoName)> = group
        .batches
        .iter()
        .map(|b| (b.session.clone(), b.repo.clone()))
        .collect();
    unique.into_iter().collect()
}

/// What has landed of a release group, by repo: the entry of every proof with
/// the batch it is for, the last batch first.
type Landed = BTreeMap<RepoName, Vec<(strata_types::Batch, Value)>>;

/// The batches of `group` that are left to publish, and the proofs of the
/// others: all of their content has landed.
fn rerun_plan(
    core: &Core,
    rows: &[strata_store::PublishRecord],
    group: &strata_types::ReleaseGroup,
) -> Result<(strata_types::ReleaseGroup, Landed)> {
    if group.batches.is_empty() {
        return Err(StrataError::new(
            Code::InvalidInput,
            "the release group has no batch",
        ));
    }
    let mut kept = Vec::new();
    let mut landed = Landed::new();
    for b in &group.batches {
        let (paths, proofs) = rerun_paths(core, rows, b).map_err(|mut e| {
            // Review-2 N6: nothing is written yet; earlier landings found so far stay visible.
            if let Some(d) = e.detail.get_or_insert_with(|| json!({})).as_object_mut()
                && !landed.is_empty()
                && !d.contains_key("already_published")
            {
                let entries = landed.values().filter_map(|l| entry_now(core, l));
                d.insert("already_published".into(), entries.collect());
            }
            e
        })?;
        if paths.is_empty() && !proofs.is_empty() {
            let own = proofs.into_iter().map(|(_, v)| (b.clone(), v));
            let of_repo = landed.entry(b.repo.clone()).or_default();
            of_repo.splice(0..0, own);
        } else {
            kept.push(strata_types::Batch { paths, ..b.clone() });
        }
    }
    let group = strata_types::ReleaseGroup {
        id: group.id,
        batches: kept,
    };
    Ok((group, landed))
}

/// The entry that stands for a repo, by what is known of origin now.
fn entry_now(core: &Core, landed: &[(strata_types::Batch, Value)]) -> Option<Value> {
    let entries = landed.iter().cloned();
    one_entry(entries.map(|(b, v)| refresh_refused(core, &b, v)))
}

/// The entries of the repos of which `open` has nothing left to publish.
fn landed_whole(core: &Core, open: &strata_types::ReleaseGroup, landed: &Landed) -> Vec<Value> {
    let left = |repo: &RepoName| open.batches.iter().any(|b| b.repo == *repo);
    let whole = landed.iter().filter(|(repo, _)| !left(repo));
    whole.filter_map(|(_, l)| entry_now(core, l)).collect()
}

/// After a `NoCommit` in `repo`: the entry that stands for it, now that origin
/// was fetched. `open` is what was left to publish, `landed` what was not. A
/// batch that no publish of its session explains leaves the refusal as it is,
/// unless a commit beside it was never sent: nothing else would name that one.
/// The rows are read here, after the publish: it may just have settled the row
/// of a push that timed out and landed.
fn landed_in(
    core: &Core,
    open: &strata_types::ReleaseGroup,
    landed: &Landed,
    repo: &RepoName,
) -> Option<Value> {
    let rows = core
        .store
        .publishes_for_sources(&group_sources(open))
        .ok()?;
    let own = open.batches.iter().rev().filter(|b| b.repo == *repo);
    let own: Vec<Option<_>> = own
        .map(|b| Some((b.clone(), landed_before(&rows, b)?)))
        .collect();
    let all = own.iter().all(Option::is_some);
    let dropped = landed.get(repo).into_iter().flatten().cloned();
    let found: Vec<_> = own.into_iter().flatten().chain(dropped).collect();
    let entry = entry_now(core, &found)?;
    (all || never_sent(&entry)).then_some(entry)
}

/// Review-2 N1: which selectors of `b` still go to stage on a re-run, and
/// for each of the others the `already_published` entry of its newest proof.
/// Per selector, with stage's own selection rules (`strata_publish::selection::selects`): one
/// that picks any checkpoint entry (new or changed content, exact path,
/// rename source or anything under a directory) is kept. One that picks
/// nothing (the session's content there equals its base) is dropped only
/// when the newest `Done` row of this session and repo that committed
/// files at or under it (`outcome.paths`, within a selector of that
/// session's batch) has, for each such file, the same mode and blob in its
/// commit as in the checkpoint's base, i.e. the current content is what
/// landed. Anything else is kept, and stage answers `NoMatch` honestly
/// (e.g. the session's file was later changed upstream by someone else)
/// [实现时补的决定]. Rename/type pairs are unaffected: a dropped selector
/// picked no entry. A checkpoint that cannot be read keeps the batch as is
/// (stage reports it). Read-only; git errors are returned before any write.
pub(crate) fn rerun_paths(
    core: &Core,
    rows: &[strata_store::PublishRecord],
    b: &strata_types::Batch,
) -> Result<(Vec<RepoPath>, Vec<LandedSelector>)> {
    let Ok(cp) = core.store.checkpoint(&b.session, b.checkpoint) else {
        return Ok((b.paths.clone(), Vec::new()));
    };
    let mut keep = Vec::new();
    let mut proofs = Vec::new();
    for p in &b.paths {
        if strata_publish::selection::selects(&cp, p) {
            keep.push(p.clone());
            continue;
        }
        match landed_content(core, rows, b, &cp.base.tree, p)? {
            Some(v) => proofs.push((p.clone(), v)),
            None => keep.push(p.clone()),
        }
    }
    Ok((keep, proofs))
}

/// The newest `Done` row in which `b`'s session committed files at or under
/// `p` in `b`'s repo, as `{repo, publish, commit, push}`, when every such
/// file has the same mode and object in that commit as in `base`; `None`
/// when there is no such row, the content differs, or that row's commit is
/// no longer in the repository (pruned after a replay or drop).
fn landed_content(
    core: &Core,
    rows: &[strata_store::PublishRecord],
    b: &strata_types::Batch,
    base: &strata_types::TreeOid,
    p: &RepoPath,
) -> Result<Option<Value>> {
    use strata_publish::selection::at_or_under;
    for r in rows.iter().rev() {
        if r.phase != PublishPhase::Done {
            continue;
        }
        let Some(o) = r.outcome.as_ref() else {
            continue;
        };
        let Some(commit) = o.get("commit").and_then(Value::as_str) else {
            continue;
        };
        let mine: Vec<&RepoPath> = r
            .group
            .batches
            .iter()
            .filter(|x| x.session == b.session && x.repo == b.repo)
            .flat_map(|x| x.paths.iter())
            .collect();
        let files: Vec<RepoPath> = o
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|f| {
                at_or_under(f, p.as_str()) && mine.iter().any(|q| at_or_under(f, q.as_str()))
            })
            .filter_map(|f| RepoPath::try_from(f.to_string()).ok())
            .collect();
        if files.is_empty() {
            continue;
        }
        let Ok(c) = CommitOid::try_from(commit.to_string()) else {
            return Ok(None);
        };
        let git = git_of(core, &b.repo)?;
        // Review P1-8: the row's commit may be gone (replayed or dropped
        // off the chain, then pruned by git gc). That cannot prove the
        // content landed: keep the selector, stage answers honestly.
        let then = match git.tree_of(&c).and_then(|t| git.tree_items(&t, &files)) {
            Ok(m) => m,
            Err(e) if matches!(e.code, Code::NoSuchCommit | Code::NoSuchPath) => return Ok(None),
            Err(e) => return Err(e),
        };
        let now = git.tree_items(base, &files)?;
        let key = |m: &BTreeMap<String, strata_gitio::TreeItem>, f: &RepoPath| {
            m.get(f.as_str()).map(|i| (i.mode, i.oid.clone()))
        };
        if files.iter().all(|f| key(&now, f) == key(&then, f)) {
            return Ok(Some(landed_entry(&b.repo, r.group.id, commit, o)));
        }
        return Ok(None);
    }
    Ok(None)
}

/// Review H4: the newest `Done` publish row with a commit in which `b`'s
/// session published every selector of `b` in `b`'s repo (equal, or one
/// at or under the other: review-2 N1), as an `already_published` entry
/// `{repo, publish, commit, push}`. Used only after stage said `NoCommit`
/// (nothing differs from the chain), so no content is lost.
pub(crate) fn landed_before(
    rows: &[strata_store::PublishRecord],
    b: &strata_types::Batch,
) -> Option<Value> {
    use strata_publish::selection::at_or_under;
    rows.iter().rev().find_map(|r| {
        if r.phase != PublishPhase::Done {
            return None;
        }
        let o = r.outcome.as_ref()?;
        let commit = o.get("commit").and_then(Value::as_str)?;
        let covers = r.group.batches.iter().any(|x| {
            x.session == b.session
                && x.repo == b.repo
                && b.paths.iter().all(|p| {
                    x.paths.iter().any(|q| {
                        at_or_under(p.as_str(), q.as_str()) || at_or_under(q.as_str(), p.as_str())
                    })
                })
        });
        covers.then(|| landed_entry(&b.repo, r.group.id, commit, o))
    })
}

/// The `already_published` entry of publish `id` by the `outcome` of its row.
fn landed_entry(repo: &RepoName, id: u64, commit: &str, outcome: &Value) -> Value {
    let entry = json!({ "repo": repo.as_str(), "publish": id, "commit": commit, "message_source": outcome.get("message_source"), "push": outcome.get("push").cloned().unwrap_or(Value::Null) });
    with_unsent(entry, outcome["stopped"] == INTERRUPTED)
}

/// `entry`, with `stopped` when its commit was never sent (`unsent`): the run of
/// a plan died before the push. `push: null` alone is a repo that does not push.
pub(crate) fn with_unsent(mut entry: Value, unsent: bool) -> Value {
    if unsent {
        entry["stopped"] = json!(INTERRUPTED);
    }
    entry
}

/// Whether `entry` is marked by [`with_unsent`].
pub(crate) fn never_sent(entry: &Value) -> bool {
    entry["stopped"] == INTERRUPTED
}

/// The entry that stands for a repo: the first, unless the commit of another was
/// never sent. That one must not go unsaid.
pub(crate) fn one_entry(entries: impl Iterator<Item = Value>) -> Option<Value> {
    let mut entries: Vec<Value> = entries.collect();
    let unsent = entries.iter().position(never_sent);
    (!entries.is_empty()).then(|| entries.swap_remove(unsent.unwrap_or(0)))
}

/// An `already_published` entry copies its row's `push`, and a later push leaves
/// `Refused`, or a push that was never sent ([`with_unsent`]), in place. So when
/// the entry's commit, or its replayed copy, has reached
/// `origin/<publish.branch>` since, it reads `Pushed` with `landed_later: true`.
/// Read-only; the row is not touched, and any git error leaves the entry as it
/// was.
pub(crate) fn refresh_refused(core: &Core, b: &strata_types::Batch, mut entry: Value) -> Value {
    if entry["push"]["kind"] != "Refused" && !never_sent(&entry) {
        return entry;
    }
    let landed = || -> Result<bool> {
        let git = git_of(core, &b.repo)?;
        let branch = &repo_cfg(core, &b.repo)?.publish.branch;
        let Some(tip) = git.read_ref(&strata_gitio::remote_ref("origin", branch))? else {
            return Ok(false);
        };
        let commit = entry
            .get("commit")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let commit = CommitOid::try_from(commit.to_owned())?;
        if git.is_ancestor(&commit, &tip)? {
            return Ok(true);
        }
        let id = entry.get("publish").and_then(Value::as_u64).unwrap_or(0);
        Ok(git
            .landed_copy(id, &b.repo, &b.session, &commit, &tip)?
            .is_some())
    };
    if landed().unwrap_or(false) {
        entry["push"] = json!({ "kind": "Pushed" });
        entry["landed_later"] = json!(true);
        if let Some(entry) = entry.as_object_mut() {
            entry.remove("stopped");
        }
    }
    entry
}

/// rm-followups §1.6 T2's locks: every take only if free right now (the
/// holder shows as `catch_up`), `Busy` otherwise, never waited out; the
/// rebase's take adds the du hold like [`PublishLocksDu`].
struct PublishLocksNoWait<'a> {
    pins: &'a Core,
    locks: &'a crate::locks::Locks,
    du: &'a Arc<crate::du::Du>,
}

const CATCH_UP: &str = "catch_up";

impl strata_publish::PublishLocks for PublishLocksNoWait<'_> {
    fn sync_deps(&self, repo: &RepoName, _: strata_types::SyncDeps) -> strata_types::SyncDeps {
        self.pins.effective_sync_deps(repo)
    }

    fn with_sessions(
        &self,
        sessions: &[SessionId],
        f: &mut dyn FnMut() -> strata_publish::Result<()>,
    ) -> strata_publish::Result<strata_publish::Result<()>> {
        let mut inner = None;
        self.locks.try_sessions(sessions, CATCH_UP, || {
            inner = Some(f());
            Ok(())
        })?;
        Ok(inner.unwrap_or(Ok(())))
    }

    fn with_repo(
        &self,
        repo: &RepoName,
        f: &mut dyn FnMut() -> strata_publish::Result<()>,
    ) -> strata_publish::Result<strata_publish::Result<()>> {
        let mut inner = None;
        self.locks.try_repo(repo, CATCH_UP, || {
            inner = Some(f());
            Ok(())
        })?;
        Ok(inner.unwrap_or(Ok(())))
    }

    fn with_rebase_sessions(
        &self,
        sessions: &[SessionId],
        f: &mut dyn FnMut() -> strata_publish::Result<()>,
    ) -> strata_publish::Result<strata_publish::Result<()>> {
        let ids: Vec<&str> = sessions.iter().map(SessionId::as_str).collect();
        let mut refused = None;
        let r = self.with_sessions(sessions, &mut || match self
            .du
            .hold_sessions(&ids, crate::du::HOLD_WAIT)
        {
            // Status-bar §3.1: the repo lock names the session it moves.
            Ok(_hold) => crate::locks::with_subject(only(sessions), &mut *f),
            Err(e) => {
                refused = Some(e);
                Ok(())
            }
        });
        match refused {
            Some(e) => Err(e),
            None => r,
        }
    }

    fn waits(&self) -> bool {
        false
    }
}

/// [`alert_attach`] for the first of `repos` that has a main checkout.
pub(crate) fn alert_failed_attach<'r>(
    core: &Core,
    repos: impl IntoIterator<Item = &'r RepoName>,
    e: &StrataError,
) {
    let config = &core.snapshot().expect("operation pinned").config;
    if let Some(c) = repos.into_iter().find_map(|r| config.repos.get(r)) {
        alert_attach(&core.warnings, &c.path, e);
    }
}

/// new-lock §4.1: mark a `Busy` `lock_wait` that expired before anything
/// was started as replay-safe (`detail.retry_safe: true`); any other error
/// is returned as it is.
fn certify_retry_safe(mut e: StrataError) -> StrataError {
    let lock_wait = e.code == Code::Busy
        && e.detail
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            == Some("lock_wait");
    if lock_wait && let Some(Value::Object(m)) = &mut e.detail {
        m.insert("retry_safe".into(), json!(true));
    }
    e
}

/// The session of a take of exactly one session's queue place.
fn only(sessions: &[SessionId]) -> Option<SessionId> {
    match sessions {
        [s] => Some(s.clone()),
        _ => None,
    }
}

/// publish's locks, with the du hold (status-perf D8) on the rebase's take
/// of its session: queue → du hold → repo lock. A hold that times out is
/// the take's `Busy`, which the rebase waits out like the queue's.
struct PublishLocksDu<'a> {
    pins: &'a Core,
    locks: &'a crate::locks::Locks,
    du: &'a Arc<crate::du::Du>,
    /// The repo of the `with_publish_ctx` this serves.
    repo: &'a RepoName,
    /// The step of its `publish` activity.
    step: Option<&'static str>,
}

impl strata_publish::PublishLocks for PublishLocksDu<'_> {
    fn sync_deps(&self, repo: &RepoName, _: strata_types::SyncDeps) -> strata_types::SyncDeps {
        self.pins.effective_sync_deps(repo)
    }

    /// Only publish's own step takes its sessions' queue places this way
    /// (the rebase takes them through `with_rebase_sessions`): status-bar
    /// §11.2's `publish` activity runs while it holds them.
    fn with_sessions(
        &self,
        sessions: &[SessionId],
        f: &mut dyn FnMut() -> strata_publish::Result<()>,
    ) -> strata_publish::Result<strata_publish::Result<()>> {
        strata_publish::PublishLocks::with_sessions(self.locks, sessions, &mut || {
            let _publishing = self.pins.begin_activity(
                crate::activity::Kind::Publish {
                    step: self.step,
                    sessions: sessions.to_vec(),
                },
                Some(self.repo.clone()),
                only(sessions),
            );
            crate::locks::with_subject(only(sessions), &mut *f)
        })
    }

    fn with_repo(
        &self,
        repo: &RepoName,
        f: &mut dyn FnMut() -> strata_publish::Result<()>,
    ) -> strata_publish::Result<strata_publish::Result<()>> {
        strata_publish::PublishLocks::with_repo(self.locks, repo, f)
    }

    fn with_rebase_sessions(
        &self,
        sessions: &[SessionId],
        f: &mut dyn FnMut() -> strata_publish::Result<()>,
    ) -> strata_publish::Result<strata_publish::Result<()>> {
        let ids: Vec<&str> = sessions.iter().map(SessionId::as_str).collect();
        let mut refused = None;
        let r = strata_publish::PublishLocks::with_sessions(self.locks, sessions, &mut || {
            let held = self.du.hold_sessions(&ids, crate::du::HOLD_WAIT);
            match held {
                // Status-bar §3.1: the repo lock names the session it moves.
                Ok(_hold) => crate::locks::with_subject(only(sessions), &mut *f),
                Err(e) => {
                    refused = Some(e);
                    Ok(())
                }
            }
        });
        match refused {
            Some(e) => Err(e),
            None => r,
        }
    }
}
