//! Early warnings for a committed main target. Only periodic fetch and
//! catch-up populate this cache. Neither holds a write lock during a scan.
use std::time::Duration;

use strata_publish::main_follow::PreparedMain;
use strata_store::{Health, Lifecycle, MoveState, PendingSource, RebasePending, SessionRecord};
use strata_types::{BaseGen, CommitOid, RepoName, RepoPath, RepoUpstream, SessionId};

use super::{CACHE_LIMIT, Cache, Entries, ReadMode};
use crate::{Result, main_sync::Job, startup::Core};

#[derive(PartialEq, Eq)]
pub(super) struct Key {
    session: SessionId,
    base: BaseGen, // includes the repo
    head: CommitOid,
    target: CommitOid,
    generation: u64,
    config: String,
}

impl Key {
    fn for_target(
        core: &Core,
        row: &SessionRecord,
        pending: &RebasePending,
        target: &CommitOid,
    ) -> Option<Self> {
        let repo = &pending.repo;
        let ws = row.manifest.repos.get(repo)?;
        let rec = row.workspaces.get(repo)?;
        if row.lifecycle != Lifecycle::Active
            || row.scene.is_some()
            || !ws.tracked
            || rec.health != Health::Ok
            || ws.head == *target
            || pending.head.as_deref() != Some(target.as_str())
            || pending.from_tree != ws.base.tree.as_str()
            || pending.from_deps != ws.base.deps.as_str()
            || pending.source == PendingSource::Replay
            || pending.unpushed
            || pending.reason == "publish_unfinished"
        {
            return None;
        }
        Some(Self {
            session: row.manifest.id.clone(),
            base: ws.base.clone(),
            head: ws.head.clone(),
            target: target.clone(),
            generation: rec.generation,
            config: core.cfg_hash(repo).ok()?,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Notice {
    target: CommitOid,
    shared: String,
    overlaps: Option<String>,
}

#[derive(Clone, Default)]
pub(super) struct Snapshot {
    stamp: (i128, u64),
    pub(super) shared: Vec<RepoPath>,
    pub(super) shared_count: Option<u64>,
    pub(super) overlaps: Vec<RepoPath>,
    pub(super) overlap_count: Option<u64>,
    notice: Option<Notice>,
}

impl Snapshot {
    fn new(
        target: &CommitOid,
        stamp: (i128, u64),
        edits: strata_publish::rebase::MainEdits,
    ) -> Self {
        const LIMIT: usize = 20;
        let digest = |paths: &[RepoPath]| {
            strata_session::catalog::content_hash(&serde_json::to_vec(paths).expect("path list"))
        };
        let notice = (!edits.shared.is_empty()).then(|| Notice {
            target: target.clone(),
            shared: digest(&edits.shared),
            overlaps: edits
                .overlaps
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(digest),
        });
        Self {
            stamp,
            shared_count: notice.as_ref().map(|_| edits.shared.len() as u64),
            overlap_count: edits
                .overlaps
                .as_ref()
                .filter(|_| notice.is_some())
                .map(|v| v.len() as u64),
            shared: edits.shared.into_iter().take(LIMIT).collect(),
            overlaps: edits.overlaps.into_iter().flatten().take(LIMIT).collect(),
            notice,
        }
    }

    fn consume(&self, seen: &mut Option<Notice>) -> bool {
        let Some(next) = &self.notice else {
            *seen = None;
            return false;
        };
        if let Some(prev) = seen
            && prev.target == next.target
        {
            // Activity alone cannot demote a confirmed warning or make
            // it repeat. Compare complete sets, even beyond the UI cap.
            if prev.overlaps.is_some() && self.overlap_count.is_none() {
                return false;
            }
            let fresh = if next.overlaps.is_some() {
                next.overlaps != prev.overlaps
            } else {
                next.shared != prev.shared
            };
            *seen = Some(next.clone());
            return fresh;
        }
        *seen = Some(next.clone());
        true
    }

    pub(super) fn hand_back(
        current: Option<Self>,
        reply: &mut RepoUpstream,
        seen: &mut Option<Notice>,
    ) {
        reply.overlap_escalation_new = Some(current.as_ref().is_some_and(|s| s.consume(seen)));
        let snapshot = current.unwrap_or_default();
        reply.shared_paths = snapshot.shared;
        reply.shared_count = snapshot.shared_count;
        reply.overlap_paths = snapshot.overlaps;
        reply.overlap_count = snapshot.overlap_count;
    }
}

impl Entries {
    fn edits_for(&self, key: &Key) -> Option<&Snapshot> {
        self.edits.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub(super) fn preview(
        &self,
        core: &Core,
        row: &SessionRecord,
        pending: Option<&RebasePending>,
        main: Option<&strata_types::UpstreamMain>,
    ) -> Option<Snapshot> {
        let key = Key::for_target(core, row, pending?, &main?.head)?;
        self.edits_for(&key).cloned()
    }
}

fn busy(core: &Core, id: &SessionId, repo: &RepoName) -> bool {
    core.drain.drain_requested()
        || core.locks.is_shut_down()
        || core.locks.in_flight(id).is_some()
        || core.locks.queued(id) > 0
        || core.locks.repo_waiting(repo) > 0
        || core.locks.holds().iter().any(|h| &h.repo == repo)
}

impl Cache {
    pub(crate) fn warm_edits(&self, core: &Core, ctx: &strata_deps::Ctx, main: &PreparedMain) {
        if !ctx.cfg.follow_main() {
            return;
        }
        let Some(_job) = Job::take(&core.main_sync.previewing, ctx.repo) else {
            return;
        };
        let Ok(rows) = core.store.rebase_pending(None) else {
            return;
        };
        for p in rows
            .iter()
            .filter(|p| p.repo == *ctx.repo && p.head.as_deref() == Some(main.head.as_str()))
            .filter(|p| core.usage.in_use(&core.store, &p.session))
        {
            // These scans warn early, they decide nothing: a later pass
            // makes the ones that give way here.
            if strata_apfs::walk_stopped() {
                return;
            }
            if let Err(error) = self.warm_one(core, ctx, main, p) {
                tracing::debug!(session = %p.session, repo = %p.repo, %error, "main edit preview omitted");
            }
        }
    }

    fn warm_one(
        &self,
        core: &Core,
        ctx: &strata_deps::Ctx,
        main: &PreparedMain,
        p: &RebasePending,
    ) -> Result<()> {
        let (id, repo) = (&p.session, &p.repo);
        if busy(core, id, repo) || strata_publish::pending::publishing(&core.store, id)? {
            return Ok(());
        }
        let Some(row) = core.store.session(id)? else {
            return Ok(());
        };
        let Some(key) = Key::for_target(core, &row, p, &main.head) else {
            return Ok(());
        };
        let ws = &row.manifest.repos[repo];
        if core
            .store
            .workspace_scene_live(id, repo, row.workspaces[repo].scene.is_some())?
            || core.store.move_intents(id)?.iter().any(|m| {
                m.repo == *repo && matches!(m.state, MoveState::Preparing | MoveState::Swapping)
            })
            || !self
                .graph(core, repo, ws, ReadMode::Full)?
                .is_some_and(|g| {
                    !g.diverged && g.behind > 0 && g.main.is_some_and(|t| t.head == main.head)
                })
        {
            return Ok(());
        }
        let scope = strata_session::activity_scope(ctx.cfg, ctx.git, ctx.store, ws)?;
        let skip = &ctx.cfg.rebase.quiet_skip;
        let quiet = Duration::from_secs(ctx.cfg.rebase.quiet_secs);
        let (activity, idle) =
            match strata_session::idle_activity_scoped(&ws.path, quiet, &scope, skip)? {
                Ok(a) => (a, true),
                // A shell or quiet window postpones merge3, but a stable scan
                // can still warn about files in common while the owner works.
                Err(d) if d.reason == "open_files" || d.detail.get("age_secs").is_some() => (
                    strata_session::walk_activity_scoped(&ws.path, &scope, skip)?,
                    false,
                ),
                Err(_) => return Ok(()),
            };
        let stamp = (activity.m0_ns, activity.entries);
        if activity.late.is_some() || busy(core, id, repo) {
            return Ok(());
        }
        {
            let mut cache = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(old) = cache.edits_for(&key) {
                if old.stamp == stamp
                    && (old.notice.is_none() || old.overlap_count.is_some() || !idle)
                {
                    return Ok(());
                }
                if old.stamp != stamp {
                    cache.edits.retain(|(k, _)| k != &key);
                }
            }
        }
        // A different target invalidates the advisory cache, but may have
        // left every blocking path alone. Do not redo merge3 on a cache
        // miss for an unchanged conflict, even on a periodic fetch.
        match strata_session::conflict_retry::Inputs::for_pending(p) {
            Some(inputs) if !inputs.changed(ctx.git, &ws.path, &main.tree)? => return Ok(()),
            // Older rows only have the capped list. Let T2 refresh them.
            None if p.reason == "conflicts" => return Ok(()),
            _ => {}
        }
        let edits = strata_publish::rebase::preview_main_edits(ctx, id, ws, main, idle)?;
        if busy(core, id, repo)
            || !strata_session::changed_since(&ws.path, &strata_session::baseline_of(&activity))?
                .is_empty()
            || core.store.rebase_pending_of(id, repo)?.as_ref() != Some(p)
            || core
                .store
                .session(id)?
                .as_ref()
                .and_then(|row| Key::for_target(core, row, p, &main.head))
                .as_ref()
                != Some(&key)
        {
            return Ok(());
        }
        let snapshot = Snapshot::new(&main.head, stamp, edits);
        let mut cache = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if snapshot.notice.is_none()
            && let Some(latch) = cache.escalations.get_mut(&(id.clone(), repo.clone()))
            && latch
                .edits
                .as_ref()
                .is_some_and(|seen| seen.target == main.head)
        {
            latch.edits = None;
        }
        cache.edits.retain(|(k, _)| k != &key);
        cache.edits.push_back((key, snapshot));
        while cache.edits.len() > CACHE_LIMIT {
            cache.edits.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use strata_publish::rebase::MainEdits;

    #[test]
    fn latch_tracks_confirmed_paths_past_the_cap_and_ignores_activity() {
        let target = CommitOid::try_from("a".repeat(40)).unwrap();
        let paths: Vec<_> = (0..22)
            .map(|i| RepoPath::try_from(format!("file-{i:02}")).unwrap())
            .collect();
        let result = |overlaps| {
            Snapshot::new(
                &target,
                (0, 0),
                MainEdits {
                    shared: paths.clone(),
                    overlaps,
                },
            )
        };
        let mut seen = None;
        let shared = result(None);
        assert_eq!(shared.shared.len(), 20);
        assert_eq!(shared.shared_count, Some(22));
        assert!(shared.consume(&mut seen));
        assert!(!result(Some(Vec::new())).consume(&mut seen));
        let first = result(Some(paths[..21].to_vec()));
        assert!(first.consume(&mut seen));
        assert!(!shared.consume(&mut seen));
        assert!(!first.consume(&mut seen));
        let mut changed = paths.clone();
        changed.remove(20);
        let next = result(Some(changed));
        assert_eq!(first.overlaps, next.overlaps);
        assert_eq!(next.overlap_count, Some(21));
        assert!(next.consume(&mut seen));
        assert!(!next.consume(&mut seen));
    }
}
