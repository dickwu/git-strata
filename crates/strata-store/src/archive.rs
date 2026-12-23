//! The archive of removed sessions: the pass that moves them out of the hot
//! store into monthly shards (archive_move.rs, shard.rs), and lookups. The
//! index of what is archived stays in the hot store, so listing opens no
//! shard (store.md §5.13).

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::IoSide;
use strata_types::{Code, RepoName, SessionId, StoreArchiveConfig, StrataError};

use crate::archive_move::{ELIGIBLE, Mover, delete_moved};
use crate::codec::{nonneg, ns, opt_time, parse, time};
use crate::errors::{self, NOT_WRITTEN, err, sql_read};
use crate::rm_state::{V8, user_version};
use crate::shard;
use crate::sql::{Connection, OptionalExtension, Row, SqlResult};
use crate::{CheckpointInfo, PublishRecord, Result, SessionRecord, Stop, Store};

const OP: &str = "archive";
/// No session is moved with less free disk space than this: a store whose
/// COMMIT runs out of space needs a daemon restart.
const MIN_FREE_BYTES: u64 = 512 << 20;

/// Configuration for [`Store::archive_cold_sessions`].
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveConfig {
    /// Only archive sessions removed longer ago than this.
    pub retention_secs: u64,
    /// Upper bound on sessions moved in one pass.
    pub max_sessions_per_batch: usize,
    /// If true, run [`Store::maybe_compact_hot`] after archiving.
    pub compact: bool,
    /// Minimum `freelist_count / page_count` ratio before compacting.
    pub min_freelist_ratio: f64,
    /// Minimum reclaimable freelist bytes before compacting.
    pub min_freelist_bytes: u64,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        let cfg = StoreArchiveConfig::default();
        Self {
            retention_secs: cfg.retention_secs,
            max_sessions_per_batch: cfg.max_sessions_per_batch,
            compact: false,
            min_freelist_ratio: cfg.compact_min_freelist_ratio,
            min_freelist_bytes: cfg.compact_min_freelist_bytes,
        }
    }
}

/// Summary of one [`Store::archive_cold_sessions`] pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveBatchReport {
    pub archived_sessions: u64,
    /// Rows moved to shards. The records of released snapshots, forks and merges are
    /// only deleted and do not count.
    pub archived_rows: u64,
    pub shards_touched: Vec<String>,
    /// Sessions that were eligible when the pass started.
    pub reclaimed_candidates: u64,
    pub vacuumed: bool,
    /// What the pass could not do; everything it names is still as it was.
    pub failed: Vec<ArchiveFailure>,
}

/// One thing an archive pass could not do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveFailure {
    /// `None` for the disk space check and the compaction.
    pub shard_id: Option<String>,
    /// `None` when it is not about one session.
    pub session_id: Option<String>,
    pub error: StrataError,
}

/// Metadata for one archive shard row in hot `store.db` (`archive_shards`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveShardInfo {
    pub shard_id: String,
    pub rel_path: String,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    pub session_count: u64,
    pub row_count: u64,
    pub size_bytes: u64,
}

/// Lightweight index row for one archived session in hot `store.db` (`archived_sessions`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedSessionSummary {
    pub session_id: SessionId,
    pub shard_id: String,
    pub name: Option<String>,
    pub repo_key: Option<String>,
    pub state: Option<String>,
    pub created_at: Option<SystemTime>,
    pub removed_at: Option<SystemTime>,
    pub archived_at: SystemTime,
    pub checkpoint_count: u64,
    pub publish_count: u64,
}

/// Aggregate archive statistics read solely from hot `store.db` (zero shard opens).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveStats {
    pub shard_count: u64,
    pub session_count: u64,
    pub row_count: u64,
    pub total_size_bytes: u64,
    pub shards: Vec<ArchiveShardInfo>,
}

impl ArchiveBatchReport {
    fn fail(&mut self, shard_id: Option<&str>, session_id: Option<&str>, error: StrataError) {
        self.failed.push(ArchiveFailure {
            shard_id: shard_id.map(str::to_string),
            session_id: session_id.map(str::to_string),
            error,
        });
    }
}

/// A store older than v8 (read-only handles do not migrate) has no index.
fn has_index(c: &Connection) -> Result<bool> {
    Ok(user_version(c)? >= V8)
}

fn busy() -> StrataError {
    err(
        Code::Busy,
        "a gc or another archive pass is running; try again later",
        json!({ "op": OP, "reason": "gc_running", "outcome": NOT_WRITTEN }),
    )
}

fn blobs_of(c: &Connection, session: &str) -> SqlResult<Vec<String>> {
    c.prepare(
        "SELECT blob FROM overlay_entries WHERE session = ?1 AND blob IS NOT NULL \
         UNION SELECT ours_blob FROM sync_report WHERE session = ?1 AND ours_blob IS NOT NULL",
    )?
    .query_map([session], |r| r.get(0))?
    .collect()
}

/// Sessions that may be archived, longest removed first: `(id, removed_ns)`.
fn candidates(c: &Connection, cutoff: i64) -> SqlResult<Vec<(String, i64)>> {
    let q = format!(
        "SELECT s.id, s.removed_ns FROM sessions s WHERE {ELIGIBLE} ORDER BY s.removed_ns, s.id"
    );
    c.prepare(&q)?
        .query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

const SUMMARY_COLS: &str = "session_id, shard_id, name, repo_key, state, created_at, removed_at, \
                            archived_at, checkpoint_count, publish_count";

/// The shard holding archived session `id` (id, path under `store/`) and when
/// it was archived. A read-only handle may be on a store older than v8, which
/// has no archive index and no archived session.
pub(crate) fn shard_of(c: &Connection, id: &SessionId) -> Result<Option<(String, String, i64)>> {
    if !has_index(c)? {
        return Ok(None);
    }
    c.query_row(
        "SELECT a.shard_id, s.rel_path, a.archived_at \
         FROM archived_sessions a \
         JOIN archive_shards s ON s.shard_id = a.shard_id \
         WHERE a.session_id = ?1",
        [id.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
    .map_err(sql_read)
}

fn summary_row(r: &Row) -> SqlResult<Result<ArchivedSessionSummary>> {
    let id: String = r.get(0)?;
    let shard_id: String = r.get(1)?;
    let name: Option<String> = r.get(2)?;
    let repo_key: Option<String> = r.get(3)?;
    let state: Option<String> = r.get(4)?;
    let created: Option<i64> = r.get(5)?;
    let removed: Option<i64> = r.get(6)?;
    let archived: i64 = r.get(7)?;
    let checkpoints: i64 = r.get(8)?;
    let publishes: i64 = r.get(9)?;
    Ok((|| {
        Ok(ArchivedSessionSummary {
            session_id: parse(id, "archived_sessions.session_id")?,
            shard_id,
            name,
            repo_key,
            state,
            created_at: opt_time(created),
            removed_at: opt_time(removed),
            archived_at: time(archived),
            checkpoint_count: nonneg(checkpoints, "archived_sessions.checkpoint_count")?,
            publish_count: nonneg(publishes, "archived_sessions.publish_count")?,
        })
    })())
}

const SHARD_COLS: &str =
    "shard_id, rel_path, created_at, updated_at, session_count, row_count, size_bytes";

fn shard_row(r: &Row) -> SqlResult<Result<ArchiveShardInfo>> {
    let shard_id: String = r.get(0)?;
    let rel_path: String = r.get(1)?;
    let created: i64 = r.get(2)?;
    let updated: i64 = r.get(3)?;
    let sessions: i64 = r.get(4)?;
    let rows: i64 = r.get(5)?;
    let size: i64 = r.get(6)?;
    Ok((|| {
        Ok(ArchiveShardInfo {
            shard_id,
            rel_path,
            created_at: time(created),
            updated_at: time(updated),
            session_count: nonneg(sessions, "archive_shards.session_count")?,
            row_count: nonneg(rows, "archive_shards.row_count")?,
            size_bytes: nonneg(size, "archive_shards.size_bytes")?,
        })
    })())
}

impl Store {
    pub fn archive_open_shard_count(&self) -> usize {
        self.archives.open_shard_count()
    }

    pub fn evict_idle_archive_shards(&self) -> usize {
        self.archives.evict_idle()
    }

    pub fn configure_archive_pool(&self, max_open_shards: usize, idle_ttl: Duration) {
        self.archives.configure(max_open_shards, idle_ttl);
    }

    /// Move sessions removed longer than `retention_secs` ago into their
    /// monthly shards, one at a time, then compact if asked to. `stop` ends
    /// the pass between two sessions or two transactions of a large one. A
    /// session that cannot be moved stays whole in the hot store and is
    /// listed in `failed`.
    pub fn archive_cold_sessions(
        &self,
        config: &ArchiveConfig,
        now: SystemTime,
        stop: Stop<'_>,
    ) -> Result<ArchiveBatchReport> {
        self.writable()?;
        let now_ns = ns(now, "now")?;
        let keep_ns = i64::try_from(config.retention_secs)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000_000);
        let cutoff = now_ns.saturating_sub(keep_ns);
        let mut found = self.read(|c| candidates(c, cutoff).map_err(sql_read))?;
        // What cannot be moved must not use up every pass.
        found.sort_by_cached_key(|(id, _)| self.unmoved().contains(id));
        let mut report = ArchiveBatchReport {
            reclaimed_candidates: found.len() as u64,
            ..Default::default()
        };
        if let Some(_moving) = self.try_moving() {
            self.finish_moves(stop, &mut report)?;
        }
        let max = config.max_sessions_per_batch;
        self.move_batch(&found, max, cutoff, now_ns, stop, &mut report)?;
        if config.compact && !stop() {
            let (ratio, bytes) = (config.min_freelist_ratio, config.min_freelist_bytes);
            match self.maybe_compact_hot(ratio, bytes, stop) {
                Ok(done) => report.vacuumed = done,
                Err(e) if self.is_poisoned() => return Err(e),
                Err(e) => report.fail(None, None, e),
            }
        }
        Ok(report)
    }

    /// Delete what moved sessions still have in the hot store.
    fn finish_moves(&self, stop: Stop<'_>, report: &mut ArchiveBatchReport) -> Result<()> {
        match delete_moved(self, stop) {
            Err(e) if !self.is_poisoned() => report.fail(None, None, e),
            done => done?,
        }
        Ok(())
    }

    fn room_to_archive(&self) -> Result<()> {
        let dir = self.store_dir();
        let space = strata_apfs::volume_space(&dir)
            .map_err(|e| errors::io(&e, IoSide::Read, &dir, OP, NOT_WRITTEN))?;
        if space.free >= MIN_FREE_BYTES {
            return Ok(());
        }
        Err(err(
            Code::Unknown,
            "too little free disk space to archive sessions",
            json!({ "reason": "low_disk_space", "op": OP, "outcome": NOT_WRITTEN,
                    "free_bytes": space.free, "needed_bytes": MIN_FREE_BYTES }),
        ))
    }

    fn move_batch(
        &self,
        found: &[(String, i64)],
        max: usize,
        cutoff: i64,
        now_ns: i64,
        stop: Stop<'_>,
        report: &mut ArchiveBatchReport,
    ) -> Result<()> {
        // The sessions of one shard mostly follow each other.
        let mut open: Option<Mover<'_>> = None;
        let mut refused = Vec::new();
        let mut tried = 0;
        for (id, removed_ns) in found {
            if tried == max || stop() {
                break;
            }
            let shard_id = shard::shard_id(*removed_ns);
            if refused.contains(&shard_id) {
                continue;
            }
            let Some(_moving) = self.try_moving() else {
                if report.archived_sessions > 0 {
                    break;
                }
                return Err(busy());
            };
            if let Err(e) = self.room_to_archive() {
                report.fail(None, None, e);
                break;
            }
            let mover = match open.take().filter(|m| m.shard_id == shard_id) {
                Some(m) => m,
                None => match Mover::open(self, &shard_id) {
                    Ok(m) => m,
                    Err(e) => {
                        report.fail(Some(&shard_id), None, e);
                        refused.push(shard_id);
                        continue;
                    }
                },
            };
            tried += 1;
            let moved = mover.move_session(id, cutoff, now_ns, stop);
            if self.enter_move(id, &shard_id, moved, report)? {
                self.finish_moves(stop, report)?;
            }
            open = Some(mover);
        }
        Ok(())
    }

    /// Enter what became of one session in the report. `true`: it was moved.
    fn enter_move(
        &self,
        id: &str,
        shard_id: &str,
        moved: Result<Option<u64>>,
        report: &mut ArchiveBatchReport,
    ) -> Result<bool> {
        match moved {
            Ok(None) => Ok(false),
            Ok(Some(rows)) => {
                self.unmoved().remove(id);
                report.archived_sessions += 1;
                report.archived_rows += rows;
                if !report.shards_touched.iter().any(|s| s == shard_id) {
                    report.shards_touched.push(shard_id.to_string());
                }
                Ok(true)
            }
            Err(e) if self.is_poisoned() => Err(e),
            Err(e) => {
                self.unmoved().insert(id.to_string());
                report.fail(Some(shard_id), Some(id), e);
                Ok(false)
            }
        }
    }

    fn unmoved(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.unmoved.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The right to move one session. A gc has it for its whole run (it
    /// deletes rows of the same sessions), another pass for one session.
    fn try_moving(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.moving.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// The blobs that archived sessions removed at or after `cutoff` name:
    /// gc keeps them as long as it would have kept the sessions themselves.
    /// A shard whose file is gone names nothing any more; one that cannot
    /// be read is an error, because its blobs are unknown.
    pub(crate) fn archived_blobs(&self, cutoff: i64) -> Result<HashSet<String>> {
        let sessions: Vec<(String, String, String)> = self.read(|c| {
            if !has_index(c)? {
                return Ok(Vec::new());
            }
            c.prepare(
                "SELECT a.session_id, a.shard_id, s.rel_path FROM archived_sessions a \
                 JOIN archive_shards s ON s.shard_id = a.shard_id \
                 WHERE a.removed_at >= ?1 ORDER BY a.shard_id",
            )
            .and_then(|mut st| {
                st.query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect()
            })
            .map_err(sql_read)
        })?;
        let mut out = HashSet::new();
        for (id, shard_id, rel) in sessions {
            let named = self
                .archives
                .with_shard(&shard_id, &rel, |c| blobs_of(c, &id).map_err(sql_read));
            match named {
                Ok(blobs) => out.extend(blobs),
                Err(e) if e.code == Code::NoSuchPath => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    pub fn list_archived_sessions(
        &self,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<ArchivedSessionSummary>> {
        let q = format!(
            "SELECT {SUMMARY_COLS} FROM archived_sessions \
             ORDER BY removed_at DESC, archived_at DESC, session_id ASC LIMIT ?1 OFFSET ?2"
        );
        // A negative limit is none.
        let bind = [limit.map_or(-1, |n| n as i64), offset as i64];
        self.read(|c| {
            if !has_index(c)? {
                return Ok(Vec::new());
            }
            c.prepare(&q)
                .and_then(|mut st| st.query_map(bind, summary_row))
                .map_err(sql_read)?
                .map(|row| row.map_err(sql_read).flatten())
                .collect()
        })
    }

    pub fn archive_stats(&self) -> Result<ArchiveStats> {
        let q = format!("SELECT {SHARD_COLS} FROM archive_shards ORDER BY shard_id ASC");
        self.read(|c| {
            if !has_index(c)? {
                return Ok(ArchiveStats::default());
            }
            let shards = c
                .prepare(&q)
                .and_then(|mut st| st.query_map([], shard_row))
                .map_err(sql_read)?
                .map(|row| row.map_err(sql_read).flatten())
                .collect::<Result<Vec<_>>>()?;
            Ok(ArchiveStats {
                shard_count: shards.len() as u64,
                session_count: shards.iter().map(|s| s.session_count).sum(),
                row_count: shards.iter().map(|s| s.row_count).sum(),
                total_size_bytes: shards.iter().map(|s| s.size_bytes).sum(),
                shards,
            })
        })
    }

    fn lookup_archived_shard(&self, id: &SessionId) -> Result<Option<(String, String)>> {
        let found = self.read(|c| shard_of(c, id))?;
        Ok(found.map(|(shard_id, rel_path, _)| (shard_id, rel_path)))
    }

    /// Whether the index has `id`; opens no shard.
    pub fn is_archived(&self, id: &SessionId) -> Result<bool> {
        Ok(self.lookup_archived_shard(id)?.is_some())
    }

    pub fn get_archived_session(&self, id: &SessionId) -> Result<Option<SessionRecord>> {
        let Some((shard_id, rel_path)) = self.lookup_archived_shard(id)? else {
            return Ok(None);
        };
        self.archives.with_shard(&shard_id, &rel_path, |c| {
            crate::sessions::load_session_by_id(c, id)
        })
    }

    pub fn list_archived_checkpoints(
        &self,
        id: &SessionId,
        repo: Option<&RepoName>,
    ) -> Result<Vec<CheckpointInfo>> {
        let Some((shard_id, rel_path)) = self.lookup_archived_shard(id)? else {
            return Ok(Vec::new());
        };
        self.archives.with_shard(&shard_id, &rel_path, |c| {
            crate::checkpoints::list_checkpoints_on(c, id, repo)
        })
    }

    /// From the store and not from the shard: publishes stay there, and their
    /// outcome may still change after their sessions were archived.
    pub fn list_archived_publishes(&self, id: &SessionId) -> Result<Vec<PublishRecord>> {
        if !self.is_archived(id)? {
            return Ok(Vec::new());
        }
        self.read(|c| crate::records::publishes_for_session_on(c, id))
    }
}
