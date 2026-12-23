//! Move one removed session out of the hot store into its shard
//! (store.md §5.13). The order is what keeps a crash from losing a row:
//!
//! 1. copy every row into the shard and compare the copy;
//! 2. put the shard on disk;
//! 3. in one transaction on the hot store: check that its rows are still
//!    those of step 1, index the session and begin to delete them;
//! 4. delete the others.
//!
//! Until step 3 commits the session is whole in the hot store and its copy
//! counts for nothing: the next attempt replaces it. From then on the shard
//! has the session, and what step 4 did not get to is deleted by the next
//! pass ([`delete_moved`]).
//!
//! Steps 1 and 4 take many transactions for a large session, because the
//! engine holds a whole one in memory when it commits, and because every
//! other writer waits for those on the hot store.

use std::path::PathBuf;

use serde_json::json;
use strata_types::{Code, StrataError};

use crate::errors::{NOT_WRITTEN, err, sql};
use crate::pace::{MOST, Pace};
use crate::seams::Seam;
use crate::session_rows::{
    Checkpoint, PAGED, SESSION_TABLES, checkpoints, delete_some, delete_some_hot, runs,
};
use crate::sql::{Connection, SqlResult, Value, params};
use crate::txn::Tx;
use crate::{Result, Stop, Store, shard};

const OP: &str = "archive";

/// A session that may leave the hot store (alias `s`, `?1` = cutoff): removed
/// before the cutoff, with no publish or base move left open and no snapshot
/// that still pins it (snapshots.rs). An id that is in the index already names
/// another session, which must not be replaced.
pub(crate) const ELIGIBLE: &str = "s.lifecycle = 'removed' AND s.removed_ns < ?1 \
    AND NOT EXISTS (SELECT 1 FROM publish_items i JOIN publishes p ON p.id = i.publish \
                    WHERE i.session = s.id AND p.phase IN ('running', 'unknown')) \
    AND NOT EXISTS (SELECT 1 FROM move_intents m \
                    WHERE m.session = s.id AND m.state IN ('preparing', 'swapping', 'unknown')) \
    AND NOT EXISTS (SELECT 1 FROM snapshot_pins sp WHERE sp.session = s.id) \
    AND NOT EXISTS (SELECT 1 FROM archived_sessions a WHERE a.session_id = s.id)";

/// What [`Snapshot::shared`] is read from: the table, which of its rows
/// session `?1` needs, and how a shard takes them. `publishes` may differ
/// from the copy an earlier session brought along; the other three are
/// write-once.
const SHARED_TABLES: [(&str, &str, &str); 4] = [
    (
        "base_gens",
        "id IN (SELECT base_gen FROM workspaces WHERE session = ?1 \
         UNION SELECT base_gen FROM checkpoints WHERE session = ?1)",
        "INSERT OR IGNORE",
    ),
    (
        "publishes",
        "id IN (SELECT publish FROM publish_items WHERE session = ?1)",
        "INSERT OR REPLACE",
    ),
    (
        "publish_items",
        "publish IN (SELECT publish FROM publish_items WHERE session = ?1)",
        "INSERT OR IGNORE",
    ),
    (
        "refs_audit",
        "publish IN (SELECT publish FROM publish_items WHERE session = ?1)",
        "INSERT OR IGNORE",
    ),
];

type Row = Vec<Value>;

fn sqle(e: crate::sql::Error) -> StrataError {
    sql(e, OP, NOT_WRITTEN)
}

/// One table and the rows of it that belong to a session (`?1`).
struct Table {
    name: &'static str,
    select: String,
    insert: String,
}

impl Table {
    /// Takes the columns from the store itself, so none can be forgotten: a
    /// shard that lacks one refuses the INSERT.
    fn new(c: &Connection, name: &'static str, cond: &str, verb: &str) -> Result<Table> {
        let cols = c.columns(name).map_err(sqle)?;
        let numbered = |prefix: &str| -> String {
            let all: Vec<String> = (1..=cols.len()).map(|i| format!("{prefix}{i}")).collect();
            all.join(", ")
        };
        let list = cols.join(", ");
        Ok(Table {
            name,
            select: format!(
                "SELECT {list} FROM {name} WHERE {cond} ORDER BY {}",
                numbered("")
            ),
            insert: format!("{verb} INTO {name} ({list}) VALUES ({})", numbered("?")),
        })
    }

    fn rows(&self, c: &Connection, bind: &[Value]) -> Result<Vec<Row>> {
        c.rows(&self.select, bind.to_vec()).map_err(sqle)
    }
}

/// What a session consists of, read in one transaction.
struct Snapshot {
    /// Deleted from the hot store by the move (all but `PAGED`).
    own: Vec<(Table, Vec<Row>)>,
    /// Rows other sessions may need too: copied, so that a shard can be read
    /// alone, but never deleted here.
    shared: Vec<(Table, Vec<Row>)>,
    paged: Table,
    checkpoints: Vec<Checkpoint>,
    entries: i64,
}

impl Snapshot {
    /// `None`: the session is not eligible.
    fn load(c: &Connection, id: &str, cutoff: i64) -> Result<Option<Snapshot>> {
        if !eligible(c, id, cutoff)? {
            return Ok(None);
        }
        let bind = [Value::Text(id.to_string())];
        let read = |name, cond: &str, verb| -> Result<(Table, Vec<Row>)> {
            let t = Table::new(c, name, cond, verb)?;
            let rows = t.rows(c, &bind)?;
            Ok((t, rows))
        };
        let own = SESSION_TABLES
            .into_iter()
            .filter(|(name, _)| *name != PAGED)
            .map(|(name, key)| read(name, &format!("{key} = ?1"), "INSERT"))
            .collect::<Result<_>>()?;
        let shared = SHARED_TABLES
            .into_iter()
            .map(|(name, cond, verb)| read(name, cond, verb))
            .collect::<Result<_>>()?;
        let checkpoints = checkpoints(c, id).map_err(sqle)?;
        let entries = count_entries(c, id)?;
        let expected = checkpoints.iter().map(|cp| cp.entries).sum();
        if entries != expected {
            return Err(incomplete(id, expected, entries));
        }
        Ok(Some(Snapshot {
            own,
            shared,
            paged: Table::new(c, PAGED, "session = ?1 AND checkpoint = ?2", "INSERT")?,
            checkpoints,
            entries,
        }))
    }

    /// The first table whose rows in `c` are not exactly these.
    fn differs_from(&self, c: &Connection, id: &str) -> Result<Option<&'static str>> {
        let bind = [Value::Text(id.to_string())];
        for (t, rows) in self.own.iter().chain(&self.shared) {
            if t.rows(c, &bind)? != *rows {
                return Ok(Some(t.name));
            }
        }
        Ok((count_entries(c, id)? != self.entries).then_some(PAGED))
    }

    /// Rows the move takes to the shard.
    fn moved_rows(&self) -> i64 {
        let own: usize = self.own.iter().map(|(_, rows)| rows.len()).sum();
        own as i64 + self.entries
    }
}

fn eligible(c: &Connection, id: &str, cutoff: i64) -> Result<bool> {
    c.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM sessions s WHERE s.id = ?2 AND {ELIGIBLE})"),
        params![cutoff, id],
        |r| r.get(0),
    )
    .map_err(sqle)
}

/// Up to 0.3.14 a gc deleted the entries of all its sessions first. One that
/// was interrupted has left sessions that must not be filed as complete. If it
/// got as far as their checkpoints, nothing tells them from sessions that never
/// had any, and they are archived like those.
fn incomplete(id: &str, expected: i64, actual: i64) -> StrataError {
    err(
        Code::Corrupt,
        format!(
            "session {id} has {actual} checkpoint entries, its checkpoints say {expected}; an interrupted `gc --store` leaves this, and the next one deletes the session"
        ),
        json!({ "reason": "entries_mismatch", "op": OP, "session": id,
                "expected": expected, "actual": actual }),
    )
}

fn count_entries(c: &Connection, id: &str) -> Result<i64> {
    c.query_row(
        &format!("SELECT count(*) FROM {PAGED} WHERE session = ?1"),
        [id],
        |r| r.get(0),
    )
    .map_err(sqle)
}

/// Step 4: delete what indexed sessions still have in the hot store. The
/// times tell such a session from another one with its id. `stop` ends this
/// between two transactions. The caller holds `Store::moving`.
pub(crate) fn delete_moved(store: &Store, stop: Stop<'_>) -> Result<()> {
    let left: Vec<String> = store.read(|c| {
        c.prepare(
            "SELECT s.id FROM sessions s WHERE s.lifecycle = 'removed' \
             AND EXISTS (SELECT 1 FROM archived_sessions a WHERE a.session_id = s.id \
                         AND a.created_at = s.created_ns AND a.removed_at = s.removed_ns)",
        )
        .and_then(|mut st| st.query_map([], |r| r.get(0))?.collect::<SqlResult<_>>())
        .map_err(sqle)
    })?;
    let mut pace = Pace::new(store);
    for id in left {
        let mut done = false;
        while !done {
            if stop() {
                return Ok(());
            }
            let batch = pace.rows();
            done = store.write_deleting_no_fk(OP, &mut pace, |c| {
                let gone = delete_some_hot(c, &id, batch).map_err(sqle)?;
                Ok(Tx::Commit(gone.all))
            })?;
        }
    }
    Ok(())
}

/// A shard open for writing.
pub(crate) struct Mover<'a> {
    store: &'a Store,
    shard: Connection,
    pub(crate) shard_id: String,
    path: PathBuf,
    /// Rows in one transaction of the shard.
    batch: i64,
}

impl<'a> Mover<'a> {
    /// A shard that is in the index has to be there: a new file in its place
    /// would hide that its sessions are missing.
    pub(crate) fn open(store: &'a Store, shard_id: &str) -> Result<Mover<'a>> {
        let store_dir = store.store_dir();
        shard::make_dir(&store_dir)?;
        let path = store_dir.join(shard::rel_path(shard_id));
        store.archives.evict_shard(shard_id);
        let known: bool = store.read(|c| {
            let q = "SELECT EXISTS (SELECT 1 FROM archive_shards WHERE shard_id = ?1)";
            c.query_row(q, [shard_id], |r| r.get(0)).map_err(sqle)
        })?;
        if known {
            shard::check_file(shard_id, &path, OP)?;
        }
        Ok(Mover {
            store,
            shard: shard::open_for_write(shard_id, &path)?,
            shard_id: shard_id.to_string(),
            path,
            batch: store.seams.batch_rows().unwrap_or(MOST).max(1) as i64,
        })
    }

    /// Steps 1 to 3 for session `id`; the number of rows moved to the shard,
    /// without its released snapshot records, which are only deleted.
    /// `None`: not eligible, changed while it was copied, or ended by `stop`;
    /// nothing moved.
    pub(crate) fn move_session(
        &self,
        id: &str,
        cutoff: i64,
        now_ns: i64,
        stop: Stop<'_>,
    ) -> Result<Option<u64>> {
        let Some(snap) = self.store.read(|c| Snapshot::load(c, id, cutoff))? else {
            return Ok(None);
        };
        if !self.copy(id, &snap, stop)? {
            return Ok(None);
        }
        let size = shard::seal(&self.shard, &self.path)?;
        if self.store.seams.hit(&Seam::ArchiveAbortBeforeDelete) {
            std::process::abort();
        }
        self.store.seams.pause_if(&Seam::ArchivePauseBeforeDelete);
        let mut pace = Pace::new(self.store);
        let batch = pace.rows();
        let moved = self.store.write_deleting_no_fk(OP, &mut pace, |c| {
            if !eligible(c, id, cutoff)? || snap.differs_from(c, id)?.is_some() {
                return Ok(Tx::Rollback(None));
            }
            let rows = snap.moved_rows();
            self.index(c, id, now_ns, rows, size)?;
            delete_some_hot(c, id, batch).map_err(sqle)?;
            Ok(Tx::Commit(Some(rows as u64)))
        })?;
        if moved.is_none() {
            // Perhaps no later pass gets to replace this copy.
            self.clear(id)?;
        }
        Ok(moved)
    }

    /// Run `f` in one transaction of the shard.
    fn in_shard<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.shard.execute_batch("BEGIN IMMEDIATE").map_err(sqle)?;
        let done = f(&self.shard).and_then(|v| {
            self.shard.execute_batch("COMMIT").map_err(sqle)?;
            Ok(v)
        });
        if done.is_err() && !self.shard.is_autocommit() {
            let _ = self.shard.execute_batch("ROLLBACK");
        }
        done
    }

    /// Step 1. Nothing reads the copy before step 3. `false`: ended by
    /// `stop`.
    fn copy(&self, id: &str, snap: &Snapshot, stop: Stop<'_>) -> Result<bool> {
        // What an attempt that never reached step 3 left behind.
        self.clear(id)?;
        let done = self.copy_rows(id, snap, stop);
        if done.is_err() {
            let _ = self.clear(id);
        }
        done
    }

    fn clear(&self, id: &str) -> Result<()> {
        loop {
            let gone = self.in_shard(|c| delete_some(c, id, self.batch).map_err(sqle))?;
            if gone.all {
                return Ok(());
            }
        }
    }

    fn copy_rows(&self, id: &str, snap: &Snapshot, stop: Stop<'_>) -> Result<bool> {
        self.in_shard(|c| {
            snap.own
                .iter()
                .chain(&snap.shared)
                .try_for_each(|(t, rows)| c.execute_many(&t.insert, rows))
                .map_err(sqle)
        })?;
        for (i, run) in runs(&snap.checkpoints, self.batch).enumerate() {
            if i > 0 && stop() {
                return Ok(false);
            }
            self.in_shard(|shard| {
                run.iter().filter(|cp| cp.entries > 0).try_for_each(|cp| {
                    let bind = [Value::Text(id.to_string()), Value::Integer(cp.id)];
                    let rows = self.store.read(|c| snap.paged.rows(c, &bind))?;
                    shard
                        .execute_many(&snap.paged.insert, &rows)
                        .map_err(sqle)?;
                    if snap.paged.rows(shard, &bind)? == rows {
                        return Ok(());
                    }
                    Err(self.bad_copy(id, snap.paged.name))
                })
            })?;
        }
        match snap.differs_from(&self.shard, id)? {
            Some(table) => Err(self.bad_copy(id, table)),
            None => Ok(true),
        }
    }

    fn bad_copy(&self, id: &str, table: &str) -> StrataError {
        err(
            Code::Unknown,
            format!(
                "the copy of session {id} in archive shard {} differs from the store; the session stays in the store",
                self.shard_id
            ),
            json!({ "reason": "archive_verify", "op": OP, "outcome": NOT_WRITTEN,
                    "session": id, "shard_id": self.shard_id, "table": table }),
        )
    }

    fn index(&self, c: &Connection, id: &str, now_ns: i64, rows: i64, size: i64) -> Result<()> {
        c.execute(
            "INSERT INTO archive_shards \
                 (shard_id, rel_path, created_at, updated_at, session_count, row_count, size_bytes) \
             VALUES (?1, ?2, ?3, ?3, 1, ?4, ?5) \
             ON CONFLICT (shard_id) DO UPDATE SET updated_at = excluded.updated_at, \
                 session_count = session_count + 1, row_count = row_count + excluded.row_count, \
                 size_bytes = excluded.size_bytes",
            params![self.shard_id, shard::rel_path(&self.shard_id), now_ns, rows, size],
        )
        .map_err(sqle)?;
        c.execute(
            "INSERT INTO archived_sessions \
                 (session_id, shard_id, name, repo_key, state, created_at, removed_at, archived_at, \
                  checkpoint_count, publish_count) \
             SELECT s.id, ?2, s.ticket, \
                 (SELECT group_concat(repo, ',') FROM (SELECT repo FROM workspaces WHERE session = ?1 ORDER BY repo)), \
                 s.lifecycle, s.created_ns, s.removed_ns, ?3, \
                 (SELECT count(*) FROM checkpoints WHERE session = ?1), \
                 (SELECT count(DISTINCT publish) FROM publish_items WHERE session = ?1) \
             FROM sessions s WHERE s.id = ?1",
            params![id, self.shard_id, now_ns],
        )
        .map_err(sqle)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::session_rows::SNAPSHOT_TABLES;
    use crate::shard::SHARD_DDL;
    use crate::sql::{self, Mode};

    fn column(c: &Connection, q: &str, i: usize) -> Vec<String> {
        let mut st = c.prepare(q).unwrap();
        st.query_map([], |r| r.get(i))
            .unwrap()
            .collect::<crate::sql::SqlResult<_>>()
            .unwrap()
    }

    fn tables(c: &Connection) -> Vec<String> {
        let q = "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name";
        column(c, q, 0)
    }

    fn database(dir: &std::path::Path, name: &str, ddl: &str) -> Connection {
        let c = sql::open(&dir.join(name), Mode::Shared).unwrap();
        c.execute_batch(ddl).unwrap();
        c
    }

    /// A migration that adds a table or a column for sessions has to extend
    /// `SESSION_TABLES` and the shards too, or archiving would drop its rows.
    #[test]
    fn session_tables_and_shards_follow_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let hot = database(
            dir.path(),
            "hot.db",
            &crate::schema::ddl(crate::schema::LATEST),
        );
        let parents: BTreeMap<String, BTreeSet<String>> = tables(&hot)
            .into_iter()
            .map(|t| {
                let q = format!("PRAGMA foreign_key_list({t})");
                let of = column(&hot, &q, 2).into_iter().collect();
                (t, of)
            })
            .collect();
        let mut found = BTreeSet::from(["sessions".to_string()]);
        while let Some(t) = parents
            .iter()
            .find(|(t, of)| !found.contains(*t) && !of.is_disjoint(&found))
        {
            found.insert(t.0.clone());
        }
        let archived = SESSION_TABLES.map(|(t, _)| t);
        // In the order in which they are deleted.
        let listed = [&SNAPSHOT_TABLES.map(|(t, _)| t)[..], &archived[..]].concat();
        let mut as_set: BTreeSet<String> = listed.iter().map(|t| t.to_string()).collect();
        // A session that has one of these is not touched (`ELIGIBLE`, gc.rs).
        as_set.insert("snapshot_pins".into());
        assert_eq!(found, as_set, "tables that refer to a session");
        for (i, t) in listed.iter().enumerate() {
            let later = |p: &String| listed[i + 1..].contains(&p.as_str()) || !found.contains(p);
            assert!(
                parents[*t].iter().all(later),
                "{t} is deleted after what it refers to"
            );
        }

        let shard = database(dir.path(), "shard.db", SHARD_DDL);
        for t in tables(&shard) {
            let q = format!("PRAGMA table_info({t})");
            let columns = |c| column(c, &q, 1).into_iter().collect::<BTreeSet<_>>();
            assert_eq!(columns(&shard), columns(&hot), "{t}");
        }
        let missing: Vec<_> = archived
            .iter()
            .filter(|t| !tables(&shard).iter().any(|s| s == *t))
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }
}
