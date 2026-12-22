//! Background cold-session auto-archiver and on-demand archive RPC handlers.
//!
//! The daemon never opens archive shard files during startup; `Store` holds an
//! empty [`ArchivePool`] that opens read-only shard handles lazily when
//! `archive.session` is requested, and this loop periodically evicts idle
//! handles while running bounded cold-session archive sweeps.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_store::{
    ArchiveBatchReport, ArchiveConfig, ArchiveShardInfo, ArchiveStats, ArchivedSessionSummary,
    CheckpointInfo, Health, Lifecycle, PublishPhase, PublishRecord, SessionRecord,
};
use strata_types::{Code, RepoName, SessionId, StoreArchiveConfig, StrataError, serde_rfc3339};

use crate::Result;
use crate::startup::Core;

const POLL_STEP: Duration = Duration::from_millis(50);
const MAX_EVICT_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) fn fmt_time(t: SystemTime) -> Result<String> {
    serde_rfc3339::format(&t).map_err(|e| StrataError::new(Code::Unknown, e))
}

pub(crate) fn fmt_opt_time(t: Option<SystemTime>) -> Result<Option<String>> {
    t.map(fmt_time).transpose()
}

fn lifecycle_str(l: Lifecycle) -> &'static str {
    match l {
        Lifecycle::Creating => "creating",
        Lifecycle::Active => "active",
        Lifecycle::Removing => "removing",
        Lifecycle::Removed => "removed",
        Lifecycle::Unknown => "unknown",
    }
}

fn health_str(h: Health) -> &'static str {
    match h {
        Health::Ok => "ok",
        Health::Unknown => "unknown",
    }
}

fn publish_phase_str(p: PublishPhase) -> &'static str {
    match p {
        PublishPhase::Running => "running",
        PublishPhase::Done => "done",
        PublishPhase::Unknown => "unknown",
    }
}

fn to_store_config(
    cfg: &StoreArchiveConfig,
    retention_secs: Option<u64>,
    max_sessions: Option<usize>,
    compact: Option<bool>,
) -> ArchiveConfig {
    ArchiveConfig {
        retention_secs: retention_secs.unwrap_or(cfg.retention_secs),
        max_sessions_per_batch: max_sessions.unwrap_or(cfg.max_sessions_per_batch),
        compact: compact.unwrap_or(true),
        min_freelist_ratio: cfg.compact_min_freelist_ratio,
        min_freelist_bytes: cfg.compact_min_freelist_bytes,
    }
}

fn shard_json(s: &ArchiveShardInfo) -> Result<Value> {
    Ok(json!({
        "shard_id": s.shard_id,
        "rel_path": s.rel_path,
        "created_at": fmt_time(s.created_at)?,
        "updated_at": fmt_time(s.updated_at)?,
        "session_count": s.session_count,
        "row_count": s.row_count,
        "size_bytes": s.size_bytes,
    }))
}

fn summary_json(s: &ArchivedSessionSummary) -> Result<Value> {
    Ok(json!({
        "session_id": s.session_id,
        "shard_id": s.shard_id,
        "name": s.name,
        "repo_key": s.repo_key,
        "state": s.state,
        "created_at": fmt_opt_time(s.created_at)?,
        "removed_at": fmt_opt_time(s.removed_at)?,
        "archived_at": fmt_time(s.archived_at)?,
        "checkpoint_count": s.checkpoint_count,
        "publish_count": s.publish_count,
    }))
}

fn session_record_json(rec: &SessionRecord) -> Result<Value> {
    let mut workspaces = serde_json::Map::new();
    for (repo, ws) in &rec.workspaces {
        workspaces.insert(
            repo.as_str().to_string(),
            json!({
                "generation": ws.generation,
                "health": health_str(ws.health),
                "scene": ws.scene,
                "conflicts": ws.conflicts,
                "retained_generated": ws.retained_generated,
            }),
        );
    }
    Ok(json!({
        "manifest": rec.manifest,
        "lifecycle": lifecycle_str(rec.lifecycle),
        "created_at": fmt_time(rec.created)?,
        "removed_at": fmt_opt_time(rec.removed)?,
        "phase": rec.phase,
        "scene": rec.scene,
        "workspaces": workspaces,
    }))
}

pub(crate) fn checkpoint_json(cp: &CheckpointInfo) -> Result<Value> {
    Ok(json!({
        "id": cp.id,
        "repo": cp.repo,
        "base": cp.base,
        "at": fmt_time(cp.at)?,
        "reason": cp.reason,
        "entries": cp.entries,
    }))
}

fn publish_json(p: &PublishRecord) -> Result<Value> {
    Ok(json!({
        "message": p.message,
        "group": p.group,
        "phase": publish_phase_str(p.phase),
        "started_at": fmt_time(p.started)?,
        "ended_at": fmt_opt_time(p.ended)?,
        "outcome": p.outcome,
    }))
}

fn report_json(report: &ArchiveBatchReport, open_shards: usize) -> Value {
    json!({
        "archived_sessions": report.archived_sessions,
        "archived_rows": report.archived_rows,
        "shards_touched": report.shards_touched,
        "reclaimed_candidates": report.reclaimed_candidates,
        "vacuumed": report.vacuumed,
        "open_shards": open_shards,
    })
}

/// `archive.stats`: read archive shard metadata from hot `store.db` (opens 0 shards).
pub(crate) fn stats(core: &Core) -> Result<Value> {
    let cfg = core.snapshot()?.config.store.archive;
    let stats: ArchiveStats = core.store.archive_stats()?;
    let shards = stats
        .shards
        .iter()
        .map(shard_json)
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "enabled": cfg.enabled,
        "shard_count": stats.shard_count,
        "session_count": stats.session_count,
        "row_count": stats.row_count,
        "total_size_bytes": stats.total_size_bytes,
        "open_shards": core.store.archive_open_shard_count(),
        "shards": shards,
    }))
}

/// `archive.list`: read archived session summaries from hot `store.db` (opens 0 shards).
pub(crate) fn list(
    core: &Core,
    limit: Option<usize>,
    offset: usize,
    repo: Option<&RepoName>,
) -> Result<Value> {
    let rows = match repo {
        None => core.store.list_archived_sessions(limit, offset)?,
        Some(target) => {
            let all = core.store.list_archived_sessions(None, 0)?;
            let iter = all
                .into_iter()
                .filter(|s| {
                    s.repo_key
                        .as_deref()
                        .is_some_and(|k| k.split(',').any(|r| r == target.as_str()))
                })
                .skip(offset);
            match limit {
                Some(n) => iter.take(n).collect(),
                None => iter.collect(),
            }
        }
    };
    let sessions = rows.iter().map(summary_json).collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "sessions": sessions,
        "open_shards": core.store.archive_open_shard_count(),
    }))
}

/// `archive.session`: lazily open only the target session's shard via `ArchivePool`
/// and return its session record, checkpoints, and publishes.
pub(crate) fn session(core: &Core, id: &SessionId) -> Result<Value> {
    let Some(rec) = core.store.get_archived_session(id)? else {
        return Err(StrataError::new(
            Code::NoSuchSession,
            format!("archived session not found: {id}"),
        ));
    };
    let checkpoints = core.store.list_archived_checkpoints(id, None)?;
    let publishes = core.store.list_archived_publishes(id)?;
    Ok(json!({
        "session": session_record_json(&rec)?,
        "checkpoints": checkpoints.iter().map(checkpoint_json).collect::<Result<Vec<_>>>()?,
        "publishes": publishes.iter().map(publish_json).collect::<Result<Vec<_>>>()?,
        "open_shards": core.store.archive_open_shard_count(),
    }))
}

/// `archive.run`: execute one bounded cold-session archive batch immediately.
pub(crate) fn run_once(
    core: &Core,
    retention_secs: Option<u64>,
    max_sessions: Option<usize>,
    compact: Option<bool>,
) -> Result<Value> {
    let cfg = core.snapshot()?.config.store.archive;
    let store_cfg = to_store_config(&cfg, retention_secs, max_sessions, compact);
    let report = core
        .store
        .archive_cold_sessions(&store_cfg, SystemTime::now())?;
    if report.archived_sessions > 0 || report.vacuumed {
        tracing::info!(
            archived_sessions = report.archived_sessions,
            archived_rows = report.archived_rows,
            reclaimed_candidates = report.reclaimed_candidates,
            vacuumed = report.vacuumed,
            shards = ?report.shards_touched,
            "store archive pass completed"
        );
    }
    Ok(report_json(&report, core.store.archive_open_shard_count()))
}

fn sleep_until_stop(dur: Duration, stop: &(dyn Fn() -> bool + Sync)) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        if stop() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(POLL_STEP));
    }
}

fn current_archive_cfg(core: &Core) -> StoreArchiveConfig {
    let _catalog = core.admit();
    core.snapshot()
        .map(|s| s.config.store.archive)
        .unwrap_or_else(|_| core.config.store.archive)
}

/// Background auto-archiver loop spawned only after the daemon reaches ready.
pub(crate) fn run(core: &Core, stop: &(dyn Fn() -> bool + Sync)) {
    crate::du::utility_io();

    let initial_delay = Duration::from_secs(current_archive_cfg(core).startup_delay_secs);
    if !initial_delay.is_zero() && sleep_until_stop(initial_delay, stop) {
        return;
    }

    let mut last_sweep: Option<Instant> = None;
    let mut last_evict = Instant::now();

    loop {
        if stop() {
            return;
        }

        let cfg = current_archive_cfg(core);

        let evict_every =
            Duration::from_secs((cfg.shard_idle_ttl_secs / 2).max(1)).min(MAX_EVICT_INTERVAL);
        if last_evict.elapsed() >= evict_every {
            let evicted = core.store.evict_idle_archive_shards();
            if evicted > 0 {
                tracing::debug!(evicted, "evicted idle archive shard handles");
            }
            last_evict = Instant::now();
        }

        let interval = Duration::from_secs(cfg.interval_secs.max(1));
        if cfg.enabled
            && last_sweep.is_none_or(|t| t.elapsed() >= interval)
            && let Some(pass) = core.drain.background("store_archive")
        {
            let store_cfg = to_store_config(&cfg, None, None, None);
            let res = catch_unwind(AssertUnwindSafe(|| {
                core.store
                    .archive_cold_sessions(&store_cfg, SystemTime::now())
            }));
            drop(pass);
            last_sweep = Some(Instant::now());
            match res {
                Ok(Ok(report)) => {
                    if report.archived_sessions > 0 || report.vacuumed {
                        tracing::info!(
                            archived_sessions = report.archived_sessions,
                            archived_rows = report.archived_rows,
                            reclaimed_candidates = report.reclaimed_candidates,
                            vacuumed = report.vacuumed,
                            shards = ?report.shards_touched,
                            "background store archive sweep completed"
                        );
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        code = ?e.code,
                        error = %e.message,
                        "background store archive sweep failed"
                    );
                }
                Err(_) => {
                    tracing::warn!("background store archive sweep panicked");
                }
            }
        }

        std::thread::sleep(POLL_STEP);
    }
}
