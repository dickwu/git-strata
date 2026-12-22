//! The background archiver and the `archive_*` methods (store.md §5.13).
//!
//! No shard is opened while the daemon starts: `archive_show` opens the one
//! it needs, and the loop here closes those that have been idle.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_store::{
    ArchiveBatchReport, ArchiveConfig, ArchiveFailure, ArchiveShardInfo, ArchiveStats,
    ArchivedSessionSummary, CheckpointInfo, Health, Lifecycle, PublishPhase, PublishRecord,
    SessionRecord,
};
use strata_types::{Code, RepoName, SessionId, StoreArchiveConfig, StrataError, serde_rfc3339};

use crate::Result;
use crate::startup::Core;

const POLL_STEP: Duration = Duration::from_millis(50);
/// How often the loop looks at the config.
const CONFIG_POLL: Duration = Duration::from_secs(1);
/// The next attempt after a pass that a gc kept from running.
const RETRY: Duration = Duration::from_secs(60);
const MAX_EVICT_INTERVAL: Duration = Duration::from_secs(30);

fn fmt_time(t: SystemTime) -> Result<String> {
    serde_rfc3339::format(&t).map_err(|e| StrataError::new(Code::Unknown, e))
}

fn fmt_opt_time(t: Option<SystemTime>) -> Result<Option<String>> {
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

fn checkpoint_json(cp: &CheckpointInfo) -> Result<Value> {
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
        "failed": report.failed,
        "open_shards": open_shards,
    })
}

/// `archive_stats`: read archive shard metadata from hot `store.db` (opens 0 shards).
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

/// `archive_list`: read archived session summaries from hot `store.db` (opens 0 shards).
pub(crate) fn list(
    core: &Core,
    limit: Option<usize>,
    offset: usize,
    repo: Option<&RepoName>,
) -> Result<Value> {
    let rows = match repo {
        None => core.store.list_archived_sessions(limit, offset)?,
        Some(target) => core
            .store
            .list_archived_sessions(None, 0)?
            .into_iter()
            .filter(|s| {
                s.repo_key
                    .as_deref()
                    .is_some_and(|k| k.split(',').any(|r| r == target.as_str()))
            })
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .collect(),
    };
    let sessions = rows.iter().map(summary_json).collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "sessions": sessions,
        "open_shards": core.store.archive_open_shard_count(),
    }))
}

/// `archive_show`: lazily open only the target session's shard via `ArchivePool`
/// and return its session record, checkpoints, and publishes.
pub(crate) fn show(core: &Core, id: &SessionId) -> Result<Value> {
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

/// `archive_run`: execute one bounded cold-session archive pass immediately.
/// It ends early once a drain or shutdown waits.
pub(crate) fn run_once(
    core: &Core,
    retention_secs: Option<u64>,
    max_sessions: Option<usize>,
    compact: Option<bool>,
) -> Result<Value> {
    let cfg = core.snapshot()?.config.store.archive;
    let store_cfg = to_store_config(&cfg, retention_secs, max_sessions, compact);
    let stop = || core.locks.is_shut_down() || core.drain.drain_requested();
    let report = core
        .store
        .archive_cold_sessions(&store_cfg, SystemTime::now(), &stop)?;
    log_report(&report, &mut Told::new());
    Ok(report_json(&report, core.store.archive_open_shard_count()))
}

/// The failures that were logged: shard, session and message.
type Told = HashSet<(Option<String>, Option<String>, String)>;

/// A session or a shard that cannot be archived fails again in every pass,
/// which is news once.
fn is_news(f: &ArchiveFailure, told: &mut Told) -> bool {
    let key = (
        f.shard_id.clone(),
        f.session_id.clone(),
        f.error.message.clone(),
    );
    f.shard_id.is_none() || told.insert(key)
}

fn log_report(report: &ArchiveBatchReport, told: &mut Told) {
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
    for f in report.failed.iter().filter(|f| is_news(f, told)) {
        tracing::warn!(
            shard = f.shard_id.as_deref(),
            session = f.session_id.as_deref(),
            code = ?f.error.code,
            error = %f.error.message,
            "store archive pass skipped something; nothing was changed for it"
        );
    }
}

/// `true` as soon as `stop` is, `false` once `dur` is over. The config allows
/// any number of seconds, so nothing here adds `dur` to a point in time.
fn sleep_until_stop(dur: Duration, stop: &(dyn Fn() -> bool + Sync)) -> bool {
    let begun = Instant::now();
    loop {
        if stop() {
            return true;
        }
        let left = dur.saturating_sub(begun.elapsed());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(POLL_STEP));
    }
}

fn current_archive_cfg(core: &Core) -> StoreArchiveConfig {
    let _catalog = core.admit();
    core.snapshot()
        .map(|s| s.config.store.archive)
        .unwrap_or_else(|_| core.config.store.archive)
}

/// Background auto-archiver loop spawned only after the daemon reaches ready.
/// It runs at normal priority: whoever else writes to the store waits while
/// it deletes rows.
pub(crate) fn run(core: &Core, stop: &(dyn Fn() -> bool + Sync)) {
    let initial_delay = Duration::from_secs(current_archive_cfg(core).startup_delay_secs);
    if sleep_until_stop(initial_delay, stop) {
        return;
    }
    let mut told = Told::new();
    let mut last_sweep = Instant::now();
    let mut wait = Duration::ZERO;
    let mut last_evict = Instant::now();
    loop {
        // Read again every round: a reload may have changed it.
        let cfg = current_archive_cfg(core);
        let evict_every =
            Duration::from_secs((cfg.shard_idle_ttl_secs / 2).max(1)).min(MAX_EVICT_INTERVAL);
        if last_evict.elapsed() >= evict_every {
            core.store.evict_idle_archive_shards();
            last_evict = Instant::now();
        }
        // A shorter interval counts at once, not after the old one.
        let interval = Duration::from_secs(cfg.interval_secs);
        if cfg.enabled && last_sweep.elapsed() >= wait.min(interval) {
            wait = sweep(core, &cfg, stop, &mut told).unwrap_or(Duration::MAX);
            last_sweep = Instant::now();
        }
        if sleep_until_stop(CONFIG_POLL, stop) {
            return;
        }
    }
}

/// One pass. `Some`: it did not get to run; try again after this long.
fn sweep(
    core: &Core,
    cfg: &StoreArchiveConfig,
    stop: &(dyn Fn() -> bool + Sync),
    told: &mut Told,
) -> Option<Duration> {
    let Some(pass) = core.drain.background("store_archive") else {
        return Some(CONFIG_POLL);
    };
    let draining = pass.yield_flag();
    let yielding = || stop() || draining.load(Ordering::SeqCst);
    let store_cfg = to_store_config(cfg, None, None, None);
    let res = catch_unwind(AssertUnwindSafe(|| {
        core.store
            .archive_cold_sessions(&store_cfg, SystemTime::now(), &yielding)
    }));
    match res {
        Ok(Ok(report)) => log_report(&report, told),
        Ok(Err(e)) if e.code == Code::Busy => return Some(RETRY),
        Ok(Err(e)) => {
            tracing::warn!(code = ?e.code, error = %e.message, "background store archive pass failed");
        }
        Err(_) => tracing::warn!("background store archive pass panicked"),
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;

    #[test]
    fn a_wait_can_be_longer_than_the_clock_counts() {
        let asked = AtomicU64::new(0);
        let stop = || asked.fetch_add(1, Ordering::SeqCst) == 2;
        assert!(sleep_until_stop(Duration::from_secs(u64::MAX), &stop));
        assert!(!sleep_until_stop(Duration::from_millis(1), &|| false));
    }

    #[test]
    fn a_failure_that_repeats_is_logged_once() {
        let failure = |shard: Option<&str>, session: Option<&str>, message: &str| ArchiveFailure {
            shard_id: shard.map(str::to_string),
            session_id: session.map(str::to_string),
            error: StrataError::new(Code::Unknown, message),
        };
        let mut told = Told::new();
        let mut news = |f: &ArchiveFailure| is_news(f, &mut told);
        let session = failure(Some("2025-01"), Some("s-aaaaaaaa"), "one");
        assert!(news(&session) && !news(&session));
        assert!(news(&failure(Some("2025-01"), Some("s-aaaaaaaa"), "two")));
        assert!(news(&failure(Some("2025-01"), None, "one")));
        // This passes and comes back.
        let space = failure(None, None, "too little free disk space");
        assert!(news(&space) && news(&space));
    }
}
