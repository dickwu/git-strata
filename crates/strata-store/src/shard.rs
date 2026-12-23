//! Archive shards: `store/archives/<YYYY-MM>.db` holds the rows of sessions
//! removed in that month (store.md §5.13). The archiver writes them
//! (archive_move.rs); lookups open them on demand through [`ArchivePool`].
//! Opening a store opens none of them.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::json;
use strata_apfs::{IoSide, retry_eintr};
use strata_types::{Code, StrataError};

use crate::Result;
use crate::errors::{self, NOT_WRITTEN, err, sql};
use crate::open::{full_sync_path, pin_writer, quick_check_on};
use crate::sql::{self, Connection, Mode};

const OP_WRITE: &str = "archive";
const OP_READ: &str = "archive_read";
const MAGIC: &[u8; 16] = b"SQLite format 3\0";
const BUSY: Duration = Duration::from_secs(2);
const MAX_OPEN: usize = 4;
const IDLE_TTL: Duration = Duration::from_secs(300);
/// The store schema version whose session tables a shard has.
const SHARD_VERSION: i64 = 9;
/// The oldest one there is, of 0.3.15 to 0.3.17. It lacks `checkpoint_overlay_refs`,
/// and every list in it is its checkpoint's own.
const OLDEST_SHARD: i64 = 8;

/// The tables of a shard: those of the store without its foreign keys,
/// checks and triggers, because a shard holds a part of the rows only.
pub(crate) const SHARD_DDL: &str = r#"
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

CREATE TABLE IF NOT EXISTS checkpoint_overlay_refs (
    session    TEXT    NOT NULL,
    checkpoint INTEGER NOT NULL,
    source     INTEGER NOT NULL,
    PRIMARY KEY (session, checkpoint)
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

PRAGMA user_version = 9;
"#;

/// The month (UTC) a shard is named after.
pub(crate) fn shard_id(removed_ns: i64) -> String {
    let secs = removed_ns.div_euclid(1_000_000_000);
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

/// Where a shard lies below `store/`.
pub(crate) fn rel_path(shard_id: &str) -> String {
    format!("archives/{shard_id}.db")
}

fn bad_shard(shard_id: &str, path: &Path, op: &str, what: &str) -> StrataError {
    err(
        Code::Corrupt,
        format!("archive shard {shard_id} at {} {what}", path.display()),
        json!({ "reason": "archive_shard_corrupt", "shard_id": shard_id,
                "path": path.to_string_lossy(), "op": op }),
    )
}

/// Create `store/archives/` if it is missing; its entry is on disk when
/// this returns.
pub(crate) fn make_dir(store_dir: &Path) -> Result<()> {
    let dir = store_dir.join("archives");
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(errors::io(&e, IoSide::Write, &dir, OP_WRITE, NOT_WRITTEN)),
    }
    full_sync_path(store_dir, OP_WRITE, NOT_WRITTEN)
}

/// Open a shard for writing: create it, or bring it to `SHARD_VERSION`. A
/// damaged one is refused, so that no session is ever moved into it.
pub(crate) fn open_for_write(shard_id: &str, path: &Path) -> Result<Connection> {
    let sqle = |e| errors::with(sql(e, OP_WRITE, NOT_WRITTEN), "shard_id", shard_id);
    let refuse = |what: &str| Err(bad_shard(shard_id, path, OP_WRITE, what));
    let c = sql::open(path, Mode::Shared).map_err(sqle)?;
    let mode: String = c
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .map_err(sqle)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return refuse("is not in WAL mode");
    }
    pin_writer(&c, OP_WRITE)?;
    c.busy_timeout(BUSY).map_err(sqle)?;
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sqle)?;
    let tables: i64 = c
        .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))
        .map_err(sqle)?;
    match (version, tables) {
        (0, 0) => {}
        (OLDEST_SHARD..=SHARD_VERSION, _) => quick_check_on(&c)?,
        _ => return refuse(&format!("has schema version {version}")),
    }
    if version < SHARD_VERSION {
        // Creates what is missing: all of it, or what came after `version`.
        c.execute_batch(&format!("BEGIN IMMEDIATE;\n{SHARD_DDL}\nCOMMIT;"))
            .map_err(sqle)?;
    }
    Ok(c)
}

/// Put what was committed to the shard on disk, so that its rows may leave
/// the store. Returns the size of the file.
pub(crate) fn seal(c: &Connection, path: &Path) -> Result<i64> {
    // A reader may keep the WAL from being folded in; COMMIT has synced it.
    let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    full_sync_path(path, OP_WRITE, NOT_WRITTEN)?;
    if let Some(dir) = path.parent() {
        full_sync_path(dir, OP_WRITE, NOT_WRITTEN)?;
    }
    let meta = retry_eintr(|| fs::metadata(path))
        .map_err(|e| errors::io(&e, IoSide::Read, path, OP_WRITE, NOT_WRITTEN))?;
    Ok(i64::try_from(meta.len()).unwrap_or(i64::MAX))
}

fn open_for_read(shard_id: &str, path: &Path) -> Result<Connection> {
    check_file(shard_id, path, OP_READ)?;
    let sqle = |e| {
        let e = sql(e, OP_READ, NOT_WRITTEN);
        if e.code == Code::Unknown {
            let what = format!("could not be read: {}", e.message);
            return bad_shard(shard_id, path, OP_READ, &what);
        }
        e
    };
    let c = sql::open(path, Mode::Shared).map_err(sqle)?;
    c.busy_timeout(BUSY).map_err(sqle)?;
    c.execute_batch("PRAGMA query_only = 1").map_err(sqle)?;
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sqle)?;
    if !(OLDEST_SHARD..=SHARD_VERSION).contains(&version) {
        return Err(bad_shard(
            shard_id,
            path,
            OP_READ,
            &format!("has schema version {version}"),
        ));
    }
    Ok(c)
}

/// The engine would create a missing file and initialise an empty one.
pub(crate) fn check_file(shard_id: &str, path: &Path, op: &str) -> Result<()> {
    let mut magic = [0u8; 16];
    let read = retry_eintr(|| File::open(path)).and_then(|mut f| f.read_exact(&mut magic));
    match read {
        Ok(()) if &magic == MAGIC => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(err(
            Code::NoSuchPath,
            format!("archive shard {shard_id} is missing at {}", path.display()),
            json!({ "reason": "archive_shard_missing", "shard_id": shard_id,
                    "path": path.to_string_lossy(), "op": op }),
        )),
        Err(e) if e.kind() != io::ErrorKind::UnexpectedEof => {
            Err(errors::io(&e, IoSide::Read, path, op, NOT_WRITTEN))
        }
        _ => Err(bad_shard(shard_id, path, op, "is not a SQLite database")),
    }
}

struct Entry {
    shard_id: String,
    conn: Connection,
    last_used: Instant,
}

struct Pool {
    max_open: usize,
    idle_ttl: Duration,
    /// Least recently used first.
    entries: Vec<Entry>,
}

impl Pool {
    fn evict_idle(&mut self) -> usize {
        let before = self.entries.len();
        let ttl = self.idle_ttl;
        self.entries.retain(|e| e.last_used.elapsed() < ttl);
        before - self.entries.len()
    }

    /// Close the least recently used shards until at most `n` are open.
    fn shrink_to(&mut self, n: usize) {
        let excess = self.entries.len().saturating_sub(n);
        self.entries.drain(..excess);
    }
}

/// The shards lookups have open, read-only: at most `max_open`, each closed
/// after `idle_ttl` without use.
pub(crate) struct ArchivePool {
    store_dir: PathBuf,
    pool: Mutex<Pool>,
}

impl ArchivePool {
    pub(crate) fn new(store_dir: PathBuf) -> Self {
        let pool = Pool {
            max_open: MAX_OPEN,
            idle_ttl: IDLE_TTL,
            entries: Vec::new(),
        };
        Self {
            store_dir,
            pool: Mutex::new(pool),
        }
    }

    fn pool(&self) -> MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn configure(&self, max_open: usize, idle_ttl: Duration) {
        let mut p = self.pool();
        p.max_open = max_open;
        p.idle_ttl = idle_ttl;
        p.shrink_to(max_open);
    }

    pub(crate) fn open_shard_count(&self) -> usize {
        self.pool().entries.len()
    }

    pub(crate) fn evict_idle(&self) -> usize {
        self.pool().evict_idle()
    }

    pub(crate) fn evict_shard(&self, shard_id: &str) {
        self.pool().entries.retain(|e| e.shard_id != shard_id);
    }

    pub(crate) fn close_all(&self) {
        self.pool().entries.clear();
    }

    pub(crate) fn with_shard<T>(
        &self,
        shard_id: &str,
        rel: &str,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let mut p = self.pool();
        p.evict_idle();
        let open = p.entries.iter().position(|e| e.shard_id == shard_id);
        let conn = match open.map(|i| p.entries.remove(i)) {
            Some(e) => e.conn,
            None => {
                // The only names the archiver writes; a row is not trusted
                // to stay inside `store/archives/`.
                if rel != rel_path(shard_id) || shard_id.contains(['/', '\\']) {
                    return Err(err(
                        Code::Corrupt,
                        format!("invalid archive shard path {rel:?} for shard {shard_id}"),
                        json!({ "reason": "invalid_archive_path", "shard_id": shard_id,
                                "rel_path": rel, "op": OP_READ }),
                    ));
                }
                open_for_read(shard_id, &self.store_dir.join(rel))?
            }
        };
        // A connection that failed is not kept.
        let out = f(&conn)?;
        if p.max_open > 0 {
            let room = p.max_open - 1;
            p.shrink_to(room);
            p.entries.push(Entry {
                shard_id: shard_id.to_string(),
                conn,
                last_used: Instant::now(),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shard_is_named_after_the_utc_month() {
        const DAY: i64 = 86_400 * 1_000_000_000;
        assert_eq!(shard_id(0), "1970-01");
        assert_eq!(shard_id(19_782 * DAY + DAY / 2), "2024-02");
        // The last and the first nanosecond around a month's end.
        assert_eq!(shard_id(20_454 * DAY - 1), "2025-12");
        assert_eq!(shard_id(20_454 * DAY), "2026-01");
        assert_eq!(shard_id(20_808 * DAY), "2026-12");
    }
}
