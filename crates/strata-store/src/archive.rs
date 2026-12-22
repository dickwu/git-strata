//! Hot/cold `store.db` session archiver, compaction helper, and on-demand LRU
//! read-only archive shard reader (`store/archives/YYYY-MM.db`).
//!
//! Startup (`Store::open` / `Store::open_read_only`) never opens any file under
//! `store/archives/`. Archive shards are opened lazily when an archived session,
//! its checkpoints, or its publishes are queried, and evicted by LRU capacity
//! or idle TTL.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::IoSide;
use strata_types::{Code, RepoName, SessionId};

use crate::codec::{nonneg, ns, opt_time, parse, time};
use crate::errors::{NOT_WRITTEN, err, io as io_err, poisoned, read_only_handle, sql, sql_read};
use crate::sql::{self, Connection, Mode, OptionalExtension, Value as SqlValue, params};
use crate::txn::Tx;
use crate::{CheckpointInfo, PublishRecord, Result, SessionRecord, Store};

const OP_ARCHIVE: &str = "archive_cold_sessions";
const OP_COMPACT: &str = "maybe_compact_hot";
const OP_READ: &str = "archive_read";
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const READER_BUSY_MS: u64 = 2000;
const BIND_CHUNK: usize = 400;

/// Default maximum number of archive shard connections kept open in [`ArchivePool`].
pub const DEFAULT_ARCHIVE_POOL_CAPACITY: usize = 4;
/// Default idle TTL before an unused shard handle is eligible for eviction.
pub const DEFAULT_ARCHIVE_POOL_IDLE_TTL: Duration = Duration::from_secs(300);

/// Configuration for [`Store::archive_cold_sessions`].
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveConfig {
    /// Only archive removed sessions whose `removed_ns` is older than `now - retention_secs`.
    pub retention_secs: u64,
    /// Upper bound on sessions moved in one batch so each run stays bounded.
    pub max_sessions_per_batch: usize,
    /// If true, run [`Store::maybe_compact_hot`] after archiving.
    pub compact: bool,
    /// Minimum `freelist_count / page_count` ratio before running `VACUUM`.
    pub min_freelist_ratio: f64,
    /// Minimum reclaimable freelist bytes before running `VACUUM`.
    pub min_freelist_bytes: u64,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            retention_secs: 30 * 86_400,
            max_sessions_per_batch: 50,
            compact: false,
            min_freelist_ratio: 0.20,
            min_freelist_bytes: 10 * 1024 * 1024,
        }
    }
}

/// Summary of one [`Store::archive_cold_sessions`] batch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveBatchReport {
    pub archived_sessions: u64,
    pub archived_rows: u64,
    pub shards_touched: Vec<String>,
    pub reclaimed_candidates: u64,
    pub vacuumed: bool,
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

/// Self-contained DDL for an archive shard (store/archives/YYYY-MM.db).
const ARCHIVE_SHARD_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS base_gens (
    id         INTEGER PRIMARY KEY,
    repo       TEXT    NOT NULL,
    tree       TEXT    NOT NULL,
    deps       TEXT    NOT NULL,
    created_ns INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS base_gens_by_repo_id ON base_gens (repo, id);

CREATE TABLE IF NOT EXISTS sessions (
    id         TEXT    NOT NULL PRIMARY KEY,
    ticket     TEXT,
    agent      TEXT,
    root       TEXT    NOT NULL,
    lifecycle  TEXT    NOT NULL,
    phase      TEXT,
    scene      TEXT,
    created_ns INTEGER NOT NULL,
    removed_ns INTEGER
) STRICT;

CREATE TABLE IF NOT EXISTS workspaces (
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    base_gen   INTEGER NOT NULL,
    head       TEXT    NOT NULL,
    path       TEXT    NOT NULL,
    tracked    INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    health     TEXT    NOT NULL,
    scene      TEXT,
    conflicts  TEXT    NOT NULL,
    PRIMARY KEY (session, repo)
) STRICT;

CREATE TABLE IF NOT EXISTS seeds (
    session         TEXT    NOT NULL,
    repo            TEXT    NOT NULL,
    path            TEXT    NOT NULL,
    source          TEXT    NOT NULL,
    link            TEXT,
    size            INTEGER NOT NULL,
    source_mtime_ns INTEGER NOT NULL,
    copied_ns       INTEGER NOT NULL,
    PRIMARY KEY (session, repo, path)
) STRICT;

CREATE TABLE IF NOT EXISTS move_intents (
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    n          INTEGER NOT NULL,
    to_tree    TEXT    NOT NULL,
    to_deps    TEXT    NOT NULL,
    head       TEXT    NOT NULL,
    staging    TEXT    NOT NULL,
    phase      TEXT,
    state      TEXT    NOT NULL,
    conflicts  TEXT,
    old_tree   TEXT,
    started_ns INTEGER NOT NULL,
    ended_ns   INTEGER,
    PRIMARY KEY (session, repo, n)
) STRICT;

CREATE TABLE IF NOT EXISTS move_activity (
    session          TEXT    NOT NULL,
    repo             TEXT    NOT NULL,
    n                INTEGER NOT NULL,
    policy           TEXT    NOT NULL,
    m0_ns            INTEGER NOT NULL,
    t0_ns            INTEGER NOT NULL,
    root_names_json  TEXT    NOT NULL,
    entries          INTEGER NOT NULL,
    late_writes_json TEXT,
    passes_json      TEXT,
    skip_json        TEXT,
    PRIMARY KEY (session, repo, n)
) STRICT;

CREATE TABLE IF NOT EXISTS sync_move_history (
    session         TEXT    NOT NULL,
    repo            TEXT    NOT NULL,
    n               INTEGER NOT NULL,
    resolution_json TEXT    NOT NULL,
    PRIMARY KEY (session, repo, n)
) STRICT;

CREATE TABLE IF NOT EXISTS checkpoints (
    session     TEXT    NOT NULL,
    id          INTEGER NOT NULL,
    repo        TEXT    NOT NULL,
    base_gen    INTEGER NOT NULL,
    at_ns       INTEGER NOT NULL,
    reason      TEXT    NOT NULL,
    reason_text TEXT,
    entries     INTEGER NOT NULL,
    PRIMARY KEY (session, id)
) STRICT;
CREATE INDEX IF NOT EXISTS checkpoints_by_repo ON checkpoints (session, repo, id);

CREATE TABLE IF NOT EXISTS overlay_entries (
    session    TEXT    NOT NULL,
    checkpoint INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    blob       TEXT,
    from_path  TEXT,
    mode       INTEGER NOT NULL,
    PRIMARY KEY (session, checkpoint, path)
) STRICT;

CREATE TABLE IF NOT EXISTS rebase_pending (
    session         TEXT    NOT NULL,
    repo            TEXT    NOT NULL,
    rev             INTEGER NOT NULL,
    from_tree       TEXT    NOT NULL,
    from_deps       TEXT    NOT NULL,
    head            TEXT,
    tree            TEXT,
    planned_head    TEXT,
    planned_tree    TEXT,
    planned_publish INTEGER,
    reason          TEXT    NOT NULL,
    detail_json     TEXT,
    first_at_ns     INTEGER NOT NULL,
    last_at_ns      INTEGER NOT NULL,
    attempts        INTEGER NOT NULL,
    unpushed        INTEGER NOT NULL,
    source          TEXT    NOT NULL,
    to_deps         TEXT,
    PRIMARY KEY (session, repo)
) STRICT;

CREATE TABLE IF NOT EXISTS rm_attempts (
    session     TEXT    NOT NULL PRIMARY KEY,
    at_ns       INTEGER NOT NULL,
    outcome     TEXT    NOT NULL,
    detail_json TEXT    NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS dev_ports (
    session TEXT    NOT NULL,
    repo    TEXT    NOT NULL,
    base    INTEGER NOT NULL,
    PRIMARY KEY (session, repo)
) STRICT;

CREATE TABLE IF NOT EXISTS sync_report (
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    target     TEXT    NOT NULL,
    generation INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    ours_blob  TEXT,
    hunks_json TEXT    NOT NULL,
    PRIMARY KEY (session, repo, path)
) STRICT;

CREATE TABLE IF NOT EXISTS session_marks (
    session TEXT    NOT NULL PRIMARY KEY,
    state   TEXT    NOT NULL,
    note    TEXT,
    by_kind TEXT    NOT NULL,
    at_ns   INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS publishes (
    id         INTEGER PRIMARY KEY,
    phase      TEXT    NOT NULL,
    started_ns INTEGER NOT NULL,
    ended_ns   INTEGER,
    outcome    TEXT,
    message    TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS publish_items (
    publish    INTEGER NOT NULL,
    batch      INTEGER NOT NULL,
    item       INTEGER NOT NULL,
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    checkpoint INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    PRIMARY KEY (publish, batch, item)
) STRICT;
CREATE INDEX IF NOT EXISTS publish_items_by_session ON publish_items (session, publish);

CREATE TABLE IF NOT EXISTS refs_audit (
    id        INTEGER PRIMARY KEY,
    at_ns     INTEGER NOT NULL,
    repo      TEXT    NOT NULL,
    op        TEXT    NOT NULL,
    ref_name  TEXT    NOT NULL,
    old_oid   TEXT,
    new_oid   TEXT    NOT NULL,
    outcome   TEXT    NOT NULL,
    publish   INTEGER,
    confirmed TEXT,
    detail    TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS refs_audit_by_publish ON refs_audit (publish);

PRAGMA user_version = 8;
"#;

const HOT_DELETE_TABLES: [(&str, &str); 13] = [
    ("session_marks", "session"),
    ("overlay_entries", "session"),
    ("checkpoints", "session"),
    ("seeds", "session"),
    ("move_activity", "session"),
    ("sync_move_history", "session"),
    ("move_intents", "session"),
    ("rebase_pending", "session"),
    ("rm_attempts", "session"),
    ("dev_ports", "session"),
    ("sync_report", "session"),
    ("workspaces", "session"),
    ("sessions", "id"),
];

const SESSION_COPY_TABLES: [(&str, &str, &[&str]); 13] = [
    (
        "sessions",
        "id",
        &[
            "id",
            "ticket",
            "agent",
            "root",
            "lifecycle",
            "phase",
            "scene",
            "created_ns",
            "removed_ns",
        ],
    ),
    (
        "workspaces",
        "session",
        &[
            "session",
            "repo",
            "base_gen",
            "head",
            "path",
            "tracked",
            "generation",
            "health",
            "scene",
            "conflicts",
        ],
    ),
    (
        "seeds",
        "session",
        &[
            "session",
            "repo",
            "path",
            "source",
            "link",
            "size",
            "source_mtime_ns",
            "copied_ns",
        ],
    ),
    (
        "move_intents",
        "session",
        &[
            "session",
            "repo",
            "n",
            "to_tree",
            "to_deps",
            "head",
            "staging",
            "phase",
            "state",
            "conflicts",
            "old_tree",
            "started_ns",
            "ended_ns",
        ],
    ),
    (
        "move_activity",
        "session",
        &[
            "session",
            "repo",
            "n",
            "policy",
            "m0_ns",
            "t0_ns",
            "root_names_json",
            "entries",
            "late_writes_json",
            "passes_json",
            "skip_json",
        ],
    ),
    (
        "sync_move_history",
        "session",
        &["session", "repo", "n", "resolution_json"],
    ),
    (
        "checkpoints",
        "session",
        &[
            "session",
            "id",
            "repo",
            "base_gen",
            "at_ns",
            "reason",
            "reason_text",
            "entries",
        ],
    ),
    (
        "overlay_entries",
        "session",
        &[
            "session",
            "checkpoint",
            "path",
            "kind",
            "blob",
            "from_path",
            "mode",
        ],
    ),
    (
        "rebase_pending",
        "session",
        &[
            "session",
            "repo",
            "rev",
            "from_tree",
            "from_deps",
            "head",
            "tree",
            "planned_head",
            "planned_tree",
            "planned_publish",
            "reason",
            "detail_json",
            "first_at_ns",
            "last_at_ns",
            "attempts",
            "unpushed",
            "source",
            "to_deps",
        ],
    ),
    (
        "rm_attempts",
        "session",
        &["session", "at_ns", "outcome", "detail_json"],
    ),
    ("dev_ports", "session", &["session", "repo", "base"]),
    (
        "sync_report",
        "session",
        &[
            "session",
            "repo",
            "target",
            "generation",
            "path",
            "kind",
            "ours_blob",
            "hunks_json",
        ],
    ),
    (
        "session_marks",
        "session",
        &["session", "state", "note", "by_kind", "at_ns"],
    ),
];

const BASE_GEN_COLS: &[&str] = &["id", "repo", "tree", "deps", "created_ns"];
const PUBLISH_COLS: &[&str] = &[
    "id",
    "phase",
    "started_ns",
    "ended_ns",
    "outcome",
    "message",
];
const PUBLISH_ITEM_COLS: &[&str] = &[
    "publish",
    "batch",
    "item",
    "session",
    "repo",
    "checkpoint",
    "path",
];
const REFS_AUDIT_COLS: &[&str] = &[
    "id",
    "at_ns",
    "repo",
    "op",
    "ref_name",
    "old_oid",
    "new_oid",
    "outcome",
    "publish",
    "confirmed",
    "detail",
];

const ELIGIBLE_PREDICATE: &str = "s.lifecycle = 'removed' \
    AND s.removed_ns IS NOT NULL \
    AND s.removed_ns < ?1 \
    AND NOT EXISTS ( \
        SELECT 1 FROM publish_items pi \
        JOIN publishes p ON p.id = pi.publish \
        WHERE pi.session = s.id AND p.phase IN ('running', 'unknown') \
    ) \
    AND NOT EXISTS ( \
        SELECT 1 FROM move_intents m \
        WHERE m.session = s.id AND m.state IN ('preparing', 'swapping', 'unknown') \
    )";

struct ShardEntry {
    shard_id: String,
    conn: Connection,
    last_used: Instant,
}

struct PoolInner {
    max_open: usize,
    idle_ttl: Duration,
    entries: Vec<ShardEntry>,
}

/// On-demand LRU read-only connection pool for archive shards.
/// Opens zero files on construction.
pub struct ArchivePool {
    store_dir: PathBuf,
    inner: Mutex<PoolInner>,
}

impl ArchivePool {
    pub fn new(store_dir: PathBuf) -> Self {
        Self::with_limits(
            store_dir,
            DEFAULT_ARCHIVE_POOL_CAPACITY,
            DEFAULT_ARCHIVE_POOL_IDLE_TTL,
        )
    }

    pub fn with_limits(store_dir: PathBuf, max_open: usize, idle_ttl: Duration) -> Self {
        Self {
            store_dir,
            inner: Mutex::new(PoolInner {
                max_open,
                idle_ttl,
                entries: Vec::new(),
            }),
        }
    }

    pub fn configure(&self, max_open: usize, idle_ttl: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.max_open = max_open;
        g.idle_ttl = idle_ttl;
        while g.entries.len() > max_open {
            let evicted = g.entries.remove(0);
            let _ = evicted.conn.close();
        }
    }

    pub fn open_shard_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entries
            .len()
    }

    pub fn evict_idle(&self) -> usize {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        evict_idle_locked(&mut g, Instant::now())
    }

    pub fn evict_shard(&self, shard_id: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = g.entries.iter().position(|e| e.shard_id == shard_id) {
            let entry = g.entries.remove(pos);
            let _ = entry.conn.close();
        }
    }

    pub fn close_all(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in g.entries.drain(..) {
            let _ = entry.conn.close();
        }
    }

    pub(crate) fn with_shard<T>(
        &self,
        shard_id: &str,
        rel_path: &str,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        evict_idle_locked(&mut g, now);

        if let Some(pos) = g.entries.iter().position(|e| e.shard_id == shard_id) {
            let mut entry = g.entries.remove(pos);
            entry.last_used = now;
            let res = f(&entry.conn);
            if res.is_ok() {
                g.entries.push(entry);
            } else {
                let _ = entry.conn.close();
            }
            return res;
        }

        let path = resolve_shard_path(&self.store_dir, shard_id, rel_path)?;
        let conn = open_shard_read_only(shard_id, &path)?;
        let res = f(&conn);
        if res.is_ok() && g.max_open > 0 {
            while g.entries.len() >= g.max_open {
                let evicted = g.entries.remove(0);
                let _ = evicted.conn.close();
            }
            g.entries.push(ShardEntry {
                shard_id: shard_id.to_string(),
                conn,
                last_used: now,
            });
        } else {
            let _ = conn.close();
        }
        res
    }
}

fn evict_idle_locked(g: &mut PoolInner, now: Instant) -> usize {
    let ttl = g.idle_ttl;
    let mut kept = Vec::with_capacity(g.entries.len());
    let mut evicted = 0usize;
    for entry in g.entries.drain(..) {
        if now.duration_since(entry.last_used) >= ttl {
            let _ = entry.conn.close();
            evicted += 1;
        } else {
            kept.push(entry);
        }
    }
    g.entries = kept;
    evicted
}

fn resolve_shard_path(store_dir: &Path, shard_id: &str, rel_path: &str) -> Result<PathBuf> {
    if !rel_path.starts_with("archives/")
        || !rel_path.ends_with(".db")
        || rel_path.contains("..")
        || rel_path.contains('\\')
    {
        return Err(err(
            Code::Corrupt,
            format!("invalid archive shard path {rel_path:?} for shard {shard_id}"),
            json!({
                "reason": "invalid_archive_path",
                "shard_id": shard_id,
                "rel_path": rel_path,
                "op": OP_READ,
            }),
        ));
    }
    Ok(store_dir.join(rel_path))
}

fn open_shard_read_only(shard_id: &str, path: &Path) -> Result<Connection> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(err(
                Code::NoSuchPath,
                format!("archive shard {shard_id} is missing at {}", path.display()),
                json!({
                    "reason": "archive_shard_missing",
                    "shard_id": shard_id,
                    "path": path.to_string_lossy(),
                    "op": OP_READ,
                }),
            ));
        }
        Err(e) => return Err(io_err(&e, IoSide::Read, path, OP_READ, NOT_WRITTEN)),
    };
    if !meta.is_file() || meta.len() < SQLITE_MAGIC.len() as u64 {
        return Err(err(
            Code::Corrupt,
            format!(
                "archive shard {shard_id} at {} is not a valid SQLite database",
                path.display()
            ),
            json!({
                "reason": "archive_shard_corrupt",
                "shard_id": shard_id,
                "path": path.to_string_lossy(),
                "op": OP_READ,
            }),
        ));
    }
    let mut magic = [0u8; 16];
    {
        let mut f =
            File::open(path).map_err(|e| io_err(&e, IoSide::Read, path, OP_READ, NOT_WRITTEN))?;
        f.read_exact(&mut magic)
            .map_err(|e| io_err(&e, IoSide::Read, path, OP_READ, NOT_WRITTEN))?;
    }
    if &magic != SQLITE_MAGIC {
        return Err(err(
            Code::Corrupt,
            format!(
                "archive shard {shard_id} at {} has invalid SQLite header",
                path.display()
            ),
            json!({
                "reason": "archive_shard_corrupt",
                "shard_id": shard_id,
                "path": path.to_string_lossy(),
                "op": OP_READ,
            }),
        ));
    }

    let c = sql::open(path, Mode::Shared).map_err(|e| shard_corrupt_or_sql(e, shard_id, path))?;
    c.busy_timeout(Duration::from_millis(READER_BUSY_MS))
        .map_err(|e| shard_corrupt_or_sql(e, shard_id, path))?;
    c.execute_batch("PRAGMA query_only = 1;")
        .map_err(|e| shard_corrupt_or_sql(e, shard_id, path))?;
    let has_sessions: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'sessions'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| shard_corrupt_or_sql(e, shard_id, path))?;
    if has_sessions != 1 {
        let _ = c.close();
        return Err(err(
            Code::Corrupt,
            format!(
                "archive shard {shard_id} at {} is missing archive tables",
                path.display()
            ),
            json!({
                "reason": "archive_shard_corrupt",
                "shard_id": shard_id,
                "path": path.to_string_lossy(),
                "op": OP_READ,
            }),
        ));
    }
    Ok(c)
}

fn shard_corrupt_or_sql(e: sql::Error, shard_id: &str, path: &Path) -> strata_types::StrataError {
    let mut se = sql(e, OP_READ, NOT_WRITTEN);
    if se.code == Code::Unknown {
        se = err(
            Code::Corrupt,
            format!(
                "archive shard {shard_id} at {} could not be read: {}",
                path.display(),
                se.message
            ),
            json!({
                "reason": "archive_shard_corrupt",
                "shard_id": shard_id,
                "path": path.to_string_lossy(),
                "op": OP_READ,
            }),
        );
    }
    se
}

pub(crate) fn utc_year_month(timestamp_ns: i64) -> String {
    let secs = timestamp_ns.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}")
}

/// The shard holding archived session `id` (id, path under `store/`) and when
/// it was archived. A read-only handle may be on a store older than v8, which
/// has no archive index and no archived session.
pub(crate) fn shard_of(c: &Connection, id: &SessionId) -> Result<Option<(String, String, i64)>> {
    let indexed: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'archived_sessions'",
            [],
            |r| r.get(0),
        )
        .map_err(sql_read)?;
    if indexed == 0 {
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

fn placeholders(start: usize, n: usize) -> String {
    (start..start + n)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

struct EligibleSession {
    id: String,
    ticket: Option<String>,
    lifecycle: String,
    created_ns: i64,
    removed_ns: i64,
    shard_id: String,
}

struct SessionIndexMeta {
    session_id: String,
    name: Option<String>,
    repo_key: Option<String>,
    state: String,
    created_ns: i64,
    removed_ns: i64,
    checkpoint_count: i64,
    publish_count: i64,
}

struct CopiedTable {
    table: &'static str,
    cols: &'static [&'static str],
    rows: Vec<Vec<SqlValue>>,
}

fn read_rows(
    c: &Connection,
    sql_str: &str,
    bind: Vec<SqlValue>,
    ncols: usize,
) -> Result<Vec<Vec<SqlValue>>> {
    let mut st = c.prepare(sql_str).map_err(sql_read)?;
    let rows = st
        .query_map(bind, |r| {
            let mut vals = Vec::with_capacity(ncols);
            for i in 0..ncols {
                vals.push(r.get::<_, SqlValue>(i)?);
            }
            Ok(vals)
        })
        .map_err(sql_read)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(sql_read)?);
    }
    Ok(out)
}

fn query_in_strings(
    c: &Connection,
    table: &str,
    col: &str,
    cols: &[&str],
    ids: &[String],
) -> Result<Vec<Vec<SqlValue>>> {
    let mut out = Vec::new();
    let col_list = cols.join(", ");
    for chunk in ids.chunks(BIND_CHUNK) {
        let ph = placeholders(1, chunk.len());
        let q = format!("SELECT {col_list} FROM {table} WHERE {col} IN ({ph})");
        let bind: Vec<SqlValue> = chunk.iter().cloned().map(SqlValue::Text).collect();
        out.extend(read_rows(c, &q, bind, cols.len())?);
    }
    Ok(out)
}

fn count_in_strings(c: &Connection, table: &str, col: &str, ids: &[String]) -> Result<u64> {
    let mut total = 0u64;
    for chunk in ids.chunks(BIND_CHUNK) {
        let ph = placeholders(1, chunk.len());
        let q = format!("SELECT COUNT(*) FROM {table} WHERE {col} IN ({ph})");
        let bind: Vec<SqlValue> = chunk.iter().cloned().map(SqlValue::Text).collect();
        let n: i64 = c.query_row(&q, bind, |r| r.get(0)).map_err(sql_read)?;
        total += n.max(0) as u64;
    }
    Ok(total)
}

fn query_in_ints(
    c: &Connection,
    table: &str,
    col: &str,
    cols: &[&str],
    ids: &[i64],
) -> Result<Vec<Vec<SqlValue>>> {
    let mut out = Vec::new();
    let col_list = cols.join(", ");
    for chunk in ids.chunks(BIND_CHUNK) {
        let ph = placeholders(1, chunk.len());
        let q = format!("SELECT {col_list} FROM {table} WHERE {col} IN ({ph})");
        let bind: Vec<SqlValue> = chunk.iter().copied().map(SqlValue::Integer).collect();
        out.extend(read_rows(c, &q, bind, cols.len())?);
    }
    Ok(out)
}

fn count_in_ints(c: &Connection, table: &str, col: &str, ids: &[i64]) -> Result<u64> {
    let mut total = 0u64;
    for chunk in ids.chunks(BIND_CHUNK) {
        let ph = placeholders(1, chunk.len());
        let q = format!("SELECT COUNT(*) FROM {table} WHERE {col} IN ({ph})");
        let bind: Vec<SqlValue> = chunk.iter().copied().map(SqlValue::Integer).collect();
        let n: i64 = c.query_row(&q, bind, |r| r.get(0)).map_err(sql_read)?;
        total += n.max(0) as u64;
    }
    Ok(total)
}

fn insert_or_replace_rows(
    shard: &Connection,
    table: &str,
    cols: &[&str],
    rows: &[Vec<SqlValue>],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let col_list = cols.join(", ");
    let ph = placeholders(1, cols.len());
    let q = format!("INSERT OR REPLACE INTO {table} ({col_list}) VALUES ({ph})");
    for row in rows {
        shard
            .execute(&q, row.clone())
            .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
    }
    Ok(())
}

fn open_or_init_shard_rw(path: &Path) -> Result<Connection> {
    let c = sql::open(path, Mode::Shared).map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
    c.busy_timeout(Duration::from_millis(READER_BUSY_MS))
        .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
    let _ = c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0));
    c.execute_batch(ARCHIVE_SHARD_DDL)
        .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
    Ok(c)
}

fn shard_totals(shard: &Connection) -> Result<(i64, i64)> {
    let sessions: i64 = shard
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
    let mut rows = 0i64;
    for (table, _, _) in SESSION_COPY_TABLES {
        let n: i64 = shard
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
        rows += n;
    }
    for table in ["base_gens", "publishes", "publish_items", "refs_audit"] {
        let n: i64 = shard
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
        rows += n;
    }
    Ok((sessions, rows))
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

    pub fn archive_cold_sessions(
        &self,
        config: &ArchiveConfig,
        now: SystemTime,
    ) -> Result<ArchiveBatchReport> {
        if self.read_only {
            return Err(read_only_handle());
        }
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(poisoned());
        }
        let _gc_guard = self.gc_running.lock().unwrap_or_else(|p| p.into_inner());

        let now_ns = ns(now, "now")?;
        let retention_ns = i64::try_from(config.retention_secs)
            .unwrap_or(i64::MAX / 1_000_000_000)
            .saturating_mul(1_000_000_000);
        let cutoff_ns = now_ns.saturating_sub(retention_ns);

        let (reclaimed_candidates, batch) = self.read(|c| {
            let count_sql = format!("SELECT COUNT(*) FROM sessions s WHERE {ELIGIBLE_PREDICATE}");
            let total: i64 = c
                .query_row(&count_sql, [cutoff_ns], |r| r.get(0))
                .map_err(sql_read)?;
            if total == 0 || config.max_sessions_per_batch == 0 {
                return Ok((total.max(0) as u64, Vec::new()));
            }
            let list_sql = format!(
                "SELECT s.id, s.ticket, s.lifecycle, s.created_ns, s.removed_ns \
                 FROM sessions s WHERE {ELIGIBLE_PREDICATE} \
                 ORDER BY s.removed_ns ASC, s.id ASC LIMIT ?2"
            );
            let mut st = c.prepare(&list_sql).map_err(sql_read)?;
            let rows = st
                .query_map(
                    params![cutoff_ns, config.max_sessions_per_batch as i64],
                    |r| {
                        let removed_ns: i64 = r.get(4)?;
                        Ok(EligibleSession {
                            id: r.get(0)?,
                            ticket: r.get(1)?,
                            lifecycle: r.get(2)?,
                            created_ns: r.get(3)?,
                            removed_ns,
                            shard_id: utc_year_month(removed_ns),
                        })
                    },
                )
                .map_err(sql_read)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(sql_read)?);
            }
            Ok((total.max(0) as u64, out))
        })?;

        let mut report = ArchiveBatchReport {
            reclaimed_candidates,
            ..Default::default()
        };

        if batch.is_empty() {
            if config.compact {
                report.vacuumed =
                    self.maybe_compact_hot(config.min_freelist_ratio, config.min_freelist_bytes)?;
            }
            return Ok(report);
        }

        let mut by_shard: BTreeMap<String, Vec<EligibleSession>> = BTreeMap::new();
        for s in batch {
            by_shard.entry(s.shard_id.clone()).or_default().push(s);
        }

        let archives_dir = self.real_root.join("store").join("archives");
        fs::create_dir_all(&archives_dir)
            .map_err(|e| io_err(&e, IoSide::Write, &archives_dir, OP_ARCHIVE, NOT_WRITTEN))?;

        for (shard_id, sessions) in by_shard {
            let sids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
            let rel_path = format!("archives/{shard_id}.db");
            let shard_path = self.real_root.join("store").join(&rel_path);

            let (
                copied_session_tables,
                base_gen_ids,
                base_gen_rows,
                publish_ids,
                publish_rows,
                publish_item_rows,
                refs_audit_rows,
                index_metas,
            ) = self.read(|c| {
                let mut copied = Vec::with_capacity(SESSION_COPY_TABLES.len());
                for (table, col, cols) in SESSION_COPY_TABLES {
                    let rows = query_in_strings(c, table, col, cols, &sids)?;
                    copied.push(CopiedTable { table, cols, rows });
                }

                let mut bg_ids: BTreeSet<i64> = BTreeSet::new();
                for tbl in ["workspaces", "checkpoints"] {
                    for chunk in sids.chunks(BIND_CHUNK) {
                        let ph = placeholders(1, chunk.len());
                        let q =
                            format!("SELECT DISTINCT base_gen FROM {tbl} WHERE session IN ({ph})");
                        let bind: Vec<SqlValue> =
                            chunk.iter().cloned().map(SqlValue::Text).collect();
                        let mut st = c.prepare(&q).map_err(sql_read)?;
                        for row in st
                            .query_map(bind, |r| r.get::<_, i64>(0))
                            .map_err(sql_read)?
                        {
                            bg_ids.insert(row.map_err(sql_read)?);
                        }
                    }
                }
                let bg_list: Vec<i64> = bg_ids.into_iter().collect();
                let bg_rows = query_in_ints(c, "base_gens", "id", BASE_GEN_COLS, &bg_list)?;

                let mut pub_ids: BTreeSet<i64> = BTreeSet::new();
                let mut pub_counts_by_session: BTreeMap<String, i64> = BTreeMap::new();
                for chunk in sids.chunks(BIND_CHUNK) {
                    let ph = placeholders(1, chunk.len());
                    let q = format!(
                        "SELECT session, publish FROM publish_items WHERE session IN ({ph}) GROUP BY session, publish"
                    );
                    let bind: Vec<SqlValue> =
                        chunk.iter().cloned().map(SqlValue::Text).collect();
                    let mut st = c.prepare(&q).map_err(sql_read)?;
                    for row in st
                        .query_map(bind, |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                        .map_err(sql_read)?
                    {
                        let (sid, pid) = row.map_err(sql_read)?;
                        pub_ids.insert(pid);
                        *pub_counts_by_session.entry(sid).or_default() += 1;
                    }
                }
                let pub_list: Vec<i64> = pub_ids.into_iter().collect();
                let p_rows = query_in_ints(c, "publishes", "id", PUBLISH_COLS, &pub_list)?;
                let pi_rows =
                    query_in_ints(c, "publish_items", "publish", PUBLISH_ITEM_COLS, &pub_list)?;
                let ra_rows =
                    query_in_ints(c, "refs_audit", "publish", REFS_AUDIT_COLS, &pub_list)?;

                let mut metas = Vec::with_capacity(sessions.len());
                for s in &sessions {
                    let mut repos: Vec<String> = Vec::new();
                    {
                        let mut st = c
                            .prepare("SELECT repo FROM workspaces WHERE session = ?1 ORDER BY repo")
                            .map_err(sql_read)?;
                        for row in st
                            .query_map([s.id.as_str()], |r| r.get::<_, String>(0))
                            .map_err(sql_read)?
                        {
                            repos.push(row.map_err(sql_read)?);
                        }
                    }
                    let repo_key = if repos.is_empty() {
                        None
                    } else {
                        Some(repos.join(","))
                    };
                    let cp_count: i64 = c
                        .query_row(
                            "SELECT COUNT(*) FROM checkpoints WHERE session = ?1",
                            [s.id.as_str()],
                            |r| r.get(0),
                        )
                        .map_err(sql_read)?;
                    let pub_count = *pub_counts_by_session.get(&s.id).unwrap_or(&0);
                    metas.push(SessionIndexMeta {
                        session_id: s.id.clone(),
                        name: s.ticket.clone(),
                        repo_key,
                        state: s.lifecycle.clone(),
                        created_ns: s.created_ns,
                        removed_ns: s.removed_ns,
                        checkpoint_count: cp_count,
                        publish_count: pub_count,
                    });
                }

                Ok((
                    copied,
                    bg_list,
                    bg_rows,
                    pub_list,
                    p_rows,
                    pi_rows,
                    ra_rows,
                    metas,
                ))
            })?;

            let shard = open_or_init_shard_rw(&shard_path)?;
            let batch_rows_copied: u64 = {
                shard
                    .execute_batch("BEGIN IMMEDIATE")
                    .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
                let copy_res = (|| -> Result<u64> {
                    insert_or_replace_rows(&shard, "base_gens", BASE_GEN_COLS, &base_gen_rows)?;
                    let mut total_copied = base_gen_rows.len() as u64;
                    for ct in &copied_session_tables {
                        insert_or_replace_rows(&shard, ct.table, ct.cols, &ct.rows)?;
                        total_copied += ct.rows.len() as u64;
                    }
                    insert_or_replace_rows(&shard, "publishes", PUBLISH_COLS, &publish_rows)?;
                    insert_or_replace_rows(
                        &shard,
                        "publish_items",
                        PUBLISH_ITEM_COLS,
                        &publish_item_rows,
                    )?;
                    insert_or_replace_rows(
                        &shard,
                        "refs_audit",
                        REFS_AUDIT_COLS,
                        &refs_audit_rows,
                    )?;
                    total_copied += (publish_rows.len()
                        + publish_item_rows.len()
                        + refs_audit_rows.len()) as u64;

                    for (ct, (_, col, _)) in
                        copied_session_tables.iter().zip(SESSION_COPY_TABLES.iter())
                    {
                        let shard_cnt = count_in_strings(&shard, ct.table, col, &sids)?;
                        if shard_cnt != ct.rows.len() as u64 {
                            return Err(err(
                                Code::Unknown,
                                format!(
                                    "archive row count mismatch on {}: expected {}, got {}",
                                    ct.table,
                                    ct.rows.len(),
                                    shard_cnt
                                ),
                                json!({
                                    "reason": "archive_verify_mismatch",
                                    "table": ct.table,
                                    "shard_id": shard_id,
                                    "expected": ct.rows.len(),
                                    "actual": shard_cnt,
                                    "op": OP_ARCHIVE,
                                }),
                            ));
                        }
                    }
                    if count_in_ints(&shard, "base_gens", "id", &base_gen_ids)?
                        != base_gen_rows.len() as u64
                    {
                        return Err(err(
                            Code::Unknown,
                            "archive row count mismatch on base_gens",
                            json!({ "reason": "archive_verify_mismatch", "table": "base_gens", "shard_id": shard_id, "op": OP_ARCHIVE }),
                        ));
                    }
                    if count_in_ints(&shard, "publishes", "id", &publish_ids)?
                        != publish_rows.len() as u64
                    {
                        return Err(err(
                            Code::Unknown,
                            "archive row count mismatch on publishes",
                            json!({ "reason": "archive_verify_mismatch", "table": "publishes", "shard_id": shard_id, "op": OP_ARCHIVE }),
                        ));
                    }
                    if count_in_ints(&shard, "publish_items", "publish", &publish_ids)?
                        != publish_item_rows.len() as u64
                    {
                        return Err(err(
                            Code::Unknown,
                            "archive row count mismatch on publish_items",
                            json!({ "reason": "archive_verify_mismatch", "table": "publish_items", "shard_id": shard_id, "op": OP_ARCHIVE }),
                        ));
                    }
                    if count_in_ints(&shard, "refs_audit", "publish", &publish_ids)?
                        != refs_audit_rows.len() as u64
                    {
                        return Err(err(
                            Code::Unknown,
                            "archive row count mismatch on refs_audit",
                            json!({ "reason": "archive_verify_mismatch", "table": "refs_audit", "shard_id": shard_id, "op": OP_ARCHIVE }),
                        ));
                    }
                    Ok(total_copied)
                })();

                match copy_res {
                    Ok(n) => {
                        shard
                            .execute_batch("COMMIT")
                            .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
                        n
                    }
                    Err(e) => {
                        let _ = shard.execute_batch("ROLLBACK");
                        let _ = shard.close();
                        return Err(e);
                    }
                }
            };

            let (shard_sessions, shard_rows) = shard_totals(&shard)?;
            let _ = shard.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            shard.close().map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;

            let size_bytes = fs::metadata(&shard_path)
                .map(|m| m.len() as i64)
                .unwrap_or(0);

            let archived_in_shard = self.write(OP_ARCHIVE, |c| {
                c.execute("UPDATE strata_gc_gate SET active = 1", ())
                    .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;

                let existing_created: Option<i64> = c
                    .query_row(
                        "SELECT created_at FROM archive_shards WHERE shard_id = ?1",
                        [&shard_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
                let created_at = existing_created.unwrap_or(now_ns);

                c.execute(
                    "INSERT OR REPLACE INTO archive_shards \
                     (shard_id, rel_path, created_at, updated_at, session_count, row_count, size_bytes) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        &shard_id,
                        &rel_path,
                        created_at,
                        now_ns,
                        shard_sessions,
                        shard_rows,
                        size_bytes
                    ],
                )
                .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;

                let check_sql = format!(
                    "SELECT EXISTS (SELECT 1 FROM sessions s WHERE s.id = ?2 AND {ELIGIBLE_PREDICATE})"
                );
                let mut moved = 0u64;
                for meta in &index_metas {
                    let still_ok: bool = c
                        .query_row(&check_sql, params![cutoff_ns, &meta.session_id], |r| r.get(0))
                        .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
                    if !still_ok {
                        continue;
                    }
                    c.execute(
                        "INSERT OR REPLACE INTO archived_sessions \
                         (session_id, shard_id, name, repo_key, state, created_at, removed_at, archived_at, checkpoint_count, publish_count) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            &meta.session_id,
                            &shard_id,
                            &meta.name,
                            &meta.repo_key,
                            &meta.state,
                            meta.created_ns,
                            meta.removed_ns,
                            now_ns,
                            meta.checkpoint_count,
                            meta.publish_count
                        ],
                    )
                    .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;

                    for (table, col) in HOT_DELETE_TABLES {
                        c.execute(
                            &format!("DELETE FROM {table} WHERE {col} = ?1"),
                            [&meta.session_id],
                        )
                        .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
                    }
                    moved += 1;
                }

                c.execute("UPDATE strata_gc_gate SET active = 0", ())
                    .map_err(|e| sql(e, OP_ARCHIVE, NOT_WRITTEN))?;
                Ok(Tx::Commit(moved))
            })?;

            self.archives.evict_shard(&shard_id);

            if archived_in_shard > 0 {
                report.archived_sessions += archived_in_shard;
                report.archived_rows += batch_rows_copied;
                report.shards_touched.push(shard_id);
            }
        }

        if config.compact {
            report.vacuumed =
                self.maybe_compact_hot(config.min_freelist_ratio, config.min_freelist_bytes)?;
        }

        Ok(report)
    }

    pub fn maybe_compact_hot(
        &self,
        min_freelist_ratio: f64,
        min_freelist_bytes: u64,
    ) -> Result<bool> {
        if self.read_only {
            return Err(read_only_handle());
        }
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(poisoned());
        }
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let page_count: i64 = db
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(|e| sql(e, OP_COMPACT, NOT_WRITTEN))?;
        let freelist_count: i64 = db
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .map_err(|e| sql(e, OP_COMPACT, NOT_WRITTEN))?;
        let page_size: i64 = db
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(|e| sql(e, OP_COMPACT, NOT_WRITTEN))?;

        let page_count = page_count.max(0) as u64;
        let freelist_count = freelist_count.max(0) as u64;
        let page_size = page_size.max(0) as u64;

        if page_count == 0 || freelist_count == 0 {
            return Ok(false);
        }
        let ratio = freelist_count as f64 / page_count as f64;
        let freelist_bytes = freelist_count.saturating_mul(page_size);
        if ratio < min_freelist_ratio || freelist_bytes < min_freelist_bytes {
            return Ok(false);
        }

        // Turso's plain VACUUM is incompatible with experimental_multiprocess_wal,
        // so compact into a temporary file via VACUUM INTO, sync it, and atomically
        // swap it into store/store.db while holding the writer mutex.
        let store_dir = self.real_root.join("store");
        let tmp_dir = store_dir.join("tmp");
        fs::create_dir_all(&tmp_dir)
            .map_err(|e| io_err(&e, IoSide::Write, &tmp_dir, OP_COMPACT, NOT_WRITTEN))?;
        let tmp_path = tmp_dir.join(format!("compact-{}.db", crate::open::hex32()));
        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| {
                err(
                    Code::InvalidInput,
                    format!("non-UTF-8 compact path: {}", tmp_path.display()),
                    json!({ "op": OP_COMPACT }),
                )
            })?
            .to_string();

        if let Err(e) = db.execute("VACUUM INTO ?1", [&tmp_str]) {
            let _ = fs::remove_file(&tmp_path);
            return Err(sql(e, OP_COMPACT, NOT_WRITTEN));
        }

        // Ensure the compacted file is in WAL mode (matching store.db) and synced before swap.
        let prep = (|| -> Result<()> {
            let tc =
                sql::open(&tmp_path, Mode::Private).map_err(|e| sql(e, OP_COMPACT, NOT_WRITTEN))?;
            let _ = tc.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0));
            let _ = tc.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            tc.close().map_err(|e| sql(e, OP_COMPACT, NOT_WRITTEN))?;
            let _ = fs::remove_file(tmp_path.with_extension("db-wal"));
            let _ = fs::remove_file(tmp_path.with_extension("db-shm"));
            crate::open::full_sync_path(&tmp_path, OP_COMPACT, NOT_WRITTEN)?;
            Ok(())
        })();
        if let Err(e) = prep {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }

        {
            let mut readers = self.readers.lock().unwrap_or_else(|p| p.into_inner());
            for r in readers.drain(..) {
                let _ = r.close();
            }
        }
        let _ = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let store_db = store_dir.join("store.db");
        let placeholder = sql::open_in_memory().map_err(|e| sql(e, OP_COMPACT, NOT_WRITTEN))?;
        let old_conn = std::mem::replace(&mut *db, placeholder);
        let _ = old_conn.close();

        let _ = fs::remove_file(store_dir.join("store.db-wal"));
        let _ = fs::remove_file(store_dir.join("store.db-shm"));
        if let Err(e) = fs::rename(&tmp_path, &store_db) {
            self.poisoned.store(true, Ordering::SeqCst);
            let _ = fs::remove_file(&tmp_path);
            return Err(io_err(
                &e,
                IoSide::Write,
                &store_db,
                OP_COMPACT,
                "uncertain",
            ));
        }
        let _ = crate::open::full_sync_path(&store_dir, OP_COMPACT, "uncertain");

        match sql::open(&store_db, Mode::Shared).map_err(|e| sql(e, OP_COMPACT, "uncertain")) {
            Ok(reopened) => {
                if let Err(e) = crate::open::pin_writer(&reopened, OP_COMPACT) {
                    self.poisoned.store(true, Ordering::SeqCst);
                    let _ = reopened.close();
                    return Err(e);
                }
                *db = reopened;
                Ok(true)
            }
            Err(e) => {
                self.poisoned.store(true, Ordering::SeqCst);
                Err(e)
            }
        }
    }

    pub fn list_archived_sessions(
        &self,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<ArchivedSessionSummary>> {
        self.read(|c| {
            let (q, bind): (String, Vec<SqlValue>) = match limit {
                Some(lim) => (
                    "SELECT session_id, shard_id, name, repo_key, state, created_at, removed_at, archived_at, checkpoint_count, publish_count \
                     FROM archived_sessions ORDER BY removed_at DESC, archived_at DESC, session_id ASC LIMIT ?1 OFFSET ?2"
                        .to_string(),
                    vec![
                        SqlValue::Integer(lim as i64),
                        SqlValue::Integer(offset as i64),
                    ],
                ),
                None => (
                    "SELECT session_id, shard_id, name, repo_key, state, created_at, removed_at, archived_at, checkpoint_count, publish_count \
                     FROM archived_sessions ORDER BY removed_at DESC, archived_at DESC, session_id ASC LIMIT -1 OFFSET ?1"
                        .to_string(),
                    vec![SqlValue::Integer(offset as i64)],
                ),
            };
            let mut st = c.prepare(&q).map_err(sql_read)?;
            let rows = st
                .query_map(bind, |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, i64>(9)?,
                    ))
                })
                .map_err(sql_read)?;
            let mut out = Vec::new();
            for row in rows {
                let (
                    sid,
                    shard_id,
                    name,
                    repo_key,
                    state,
                    created_at,
                    removed_at,
                    archived_at,
                    cp_cnt,
                    pub_cnt,
                ) = row.map_err(sql_read)?;
                out.push(ArchivedSessionSummary {
                    session_id: parse(sid, "archived_sessions.session_id")?,
                    shard_id,
                    name,
                    repo_key,
                    state,
                    created_at: opt_time(created_at),
                    removed_at: opt_time(removed_at),
                    archived_at: time(archived_at),
                    checkpoint_count: nonneg(cp_cnt, "archived_sessions.checkpoint_count")?,
                    publish_count: nonneg(pub_cnt, "archived_sessions.publish_count")?,
                });
            }
            Ok(out)
        })
    }

    pub fn archive_stats(&self) -> Result<ArchiveStats> {
        self.read(|c| {
            let mut st = c
                .prepare(
                    "SELECT shard_id, rel_path, created_at, updated_at, session_count, row_count, size_bytes \
                     FROM archive_shards ORDER BY shard_id ASC",
                )
                .map_err(sql_read)?;
            let rows = st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                })
                .map_err(sql_read)?;
            let mut stats = ArchiveStats::default();
            for row in rows {
                let (
                    shard_id,
                    rel_path,
                    created_at,
                    updated_at,
                    session_count,
                    row_count,
                    size_bytes,
                ) = row.map_err(sql_read)?;
                let sc = nonneg(session_count, "archive_shards.session_count")?;
                let rc = nonneg(row_count, "archive_shards.row_count")?;
                let sb = nonneg(size_bytes, "archive_shards.size_bytes")?;
                stats.shard_count += 1;
                stats.session_count += sc;
                stats.row_count += rc;
                stats.total_size_bytes += sb;
                stats.shards.push(ArchiveShardInfo {
                    shard_id,
                    rel_path,
                    created_at: time(created_at),
                    updated_at: time(updated_at),
                    session_count: sc,
                    row_count: rc,
                    size_bytes: sb,
                });
            }
            Ok(stats)
        })
    }

    fn lookup_archived_shard(&self, id: &SessionId) -> Result<Option<(String, String)>> {
        let found = self.read(|c| shard_of(c, id))?;
        Ok(found.map(|(shard_id, rel_path, _)| (shard_id, rel_path)))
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

    pub fn list_archived_publishes(&self, id: &SessionId) -> Result<Vec<PublishRecord>> {
        let Some((shard_id, rel_path)) = self.lookup_archived_shard(id)? else {
            return Ok(Vec::new());
        };
        self.archives.with_shard(&shard_id, &rel_path, |c| {
            crate::records::publishes_for_session_on(c, id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::utc_year_month;

    #[test]
    fn utc_year_month_formats_known_dates() {
        assert_eq!(utc_year_month(0), "1970-01");
        assert_eq!(
            utc_year_month((19_782 * 86_400 + 43_200) * 1_000_000_000),
            "2024-02"
        );
        assert_eq!(utc_year_month(20_808 * 86_400 * 1_000_000_000), "2026-12");
    }
}
