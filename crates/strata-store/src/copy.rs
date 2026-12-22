//! The file compaction puts in the place of `store.db` (store.md §5.14):
//! the tables of a new store, filled with the rows of this one.
//!
//! At COMMIT the engine holds every page of the transaction in memory.
//! `VACUUM INTO` is one transaction and takes almost three times the size of
//! the store, so the rows are copied in many small ones instead.

use serde_json::json;
use strata_types::{Code, StrataError};

use crate::errors::{NOT_WRITTEN, err, sql};
use crate::sql::{Connection, SqlResult, Value};
use crate::{Result, Stop};

const OP: &str = "compact";
/// About what one transaction writes.
const BATCH_BYTES: usize = 1 << 20;
/// Pages in the WAL of the copy (16 MiB) before the engine starts it over.
const WAL_PAGES: u32 = 4096;

fn sqle(e: crate::sql::Error) -> StrataError {
    sql(e, OP, NOT_WRITTEN)
}

struct Table {
    name: String,
    /// The rows after rowid `?1` up to `?2`, each led by its rowid.
    select: String,
    insert: String,
}

/// Every table but those of the engine. It keeps the `AUTOINCREMENT`
/// counters in `sqlite_sequence` ([`counters`]); its `__turso_internal_*`
/// tables stay as CREATE TABLE made them, and SQL may not write to them.
fn tables(c: &Connection) -> SqlResult<Vec<Table>> {
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<SqlResult<_>>()?;
    names
        .into_iter()
        .filter(|n| n != "sqlite_sequence" && !n.starts_with("__turso_internal_"))
        .map(|name| {
            let cols = c.columns(&name)?;
            let marks: Vec<String> = (1..=cols.len() + 1).map(|i| format!("?{i}")).collect();
            let (cols, marks) = (cols.join(", "), marks.join(", "));
            Ok(Table {
                select: format!(
                    "SELECT rowid, {cols} FROM {name} WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid"
                ),
                insert: format!("INSERT INTO {name} (rowid, {cols}) VALUES ({marks})"),
                name,
            })
        })
        .collect()
}

/// Hand all rows of `t` to `f` in batches of about `BATCH_BYTES`, each with
/// the bounds of its rowids. `false`: ended by `stop`.
fn each_batch(
    c: &Connection,
    t: &Table,
    stop: Stop<'_>,
    mut f: impl FnMut([i64; 2], &[Vec<Value>]) -> Result<()>,
) -> Result<bool> {
    let mut after = i64::MIN;
    loop {
        if stop() {
            return Ok(false);
        }
        let (rows, last) = c
            .first_rows(&t.select, [after, i64::MAX], BATCH_BYTES)
            .map_err(sqle)?;
        let upto = match rows.last().map(|r| &r[0]) {
            Some(Value::Integer(rowid)) if !last => *rowid,
            _ => i64::MAX,
        };
        f([after, upto], &rows)?;
        if last {
            return Ok(true);
        }
        after = upto;
    }
}

/// The `AUTOINCREMENT` counters.
fn counters(c: &Connection) -> SqlResult<Vec<Vec<Value>>> {
    c.rows("SELECT name, seq FROM sqlite_sequence ORDER BY name", [])
}

/// Fill the new store `to` with the rows of `from`. `false`: ended by `stop`.
/// `to` does not check foreign keys afterwards, and its last commits may not
/// be durable.
pub(crate) fn fill(from: &Connection, to: &Connection, stop: Stop<'_>) -> Result<bool> {
    // With `synchronous = 0` the engine would never start the WAL over, and
    // it would grow to several times the copy.
    to.execute_batch(&format!(
        "PRAGMA synchronous = 1; PRAGMA wal_autocheckpoint = {WAL_PAGES}; PRAGMA foreign_keys = 0"
    ))
    .map_err(sqle)?;
    let tables = tables(to).map_err(sqle)?;
    let triggers = clear(to, &tables).map_err(sqle)?;
    for t in &tables {
        let done = each_batch(from, t, stop, |_, rows| {
            to.execute_batch("BEGIN IMMEDIATE")
                .and_then(|()| to.execute_many(&t.insert, rows))
                .and_then(|()| to.execute_batch("COMMIT"))
                .map_err(sqle)
        })?;
        if !done {
            return Ok(false);
        }
    }
    // The rows have moved the counters to their highest ids.
    let counters = counters(from).map_err(sqle)?;
    to.execute_batch("BEGIN IMMEDIATE; DELETE FROM sqlite_sequence")
        .and_then(|()| {
            to.execute_many(
                "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                &counters,
            )
        })
        .and_then(|()| to.execute_batch(&format!("{};\nCOMMIT", triggers.join(";\n"))))
        .map_err(sqle)?;
    Ok(true)
}

/// Remove the rows a new store starts with, and the triggers: they guard the
/// life of a row and would refuse to insert a finished one. Returns their
/// texts, oldest first.
fn clear(c: &Connection, tables: &[Table]) -> SqlResult<Vec<String>> {
    let triggers: Vec<(String, String)> = c
        .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' ORDER BY rowid")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<SqlResult<_>>()?;
    let drops = triggers
        .iter()
        .map(|(name, _)| format!("DROP TRIGGER {name};\n"));
    let deletes = tables.iter().map(|t| format!("DELETE FROM {};\n", t.name));
    let batch: String = drops.chain(deletes).collect();
    c.execute_batch(&format!("BEGIN IMMEDIATE;\n{batch}COMMIT"))?;
    Ok(triggers.into_iter().map(|(_, text)| text).collect())
}

/// Compare every row of `to` with `from`. `false`: ended by `stop`.
pub(crate) fn compare(from: &Connection, to: &Connection, stop: Stop<'_>) -> Result<bool> {
    for t in tables(to).map_err(sqle)? {
        let done = each_batch(from, &t, stop, |bounds, rows| {
            let theirs = to.rows(&t.select, bounds).map_err(sqle)?;
            if theirs == rows {
                return Ok(());
            }
            Err(differs(&t.name))
        })?;
        if !done {
            return Ok(false);
        }
    }
    if counters(from).map_err(sqle)? != counters(to).map_err(sqle)? {
        return Err(differs("sqlite_sequence"));
    }
    Ok(true)
}

fn differs(table: &str) -> StrataError {
    err(
        Code::Unknown,
        format!("the compacted copy differs from the store in {table}; the store is unchanged"),
        json!({ "reason": "compact_verify", "op": OP, "outcome": NOT_WRITTEN, "table": table }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open::create_private;

    const AUDIT: &str = "INSERT INTO refs_audit (id, at_ns, repo, op, ref_name, new_oid, outcome) \
        VALUES (?1, 1, 'r', 'push', 'refs/heads/main', '0123456789012345678901234567890123456789', 'pushed')";

    #[test]
    fn every_difference_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let create = |name: &str| create_private(&dir.path().join(name), OP).unwrap();
        let from = create("from.db");
        for id in 1..=3 {
            from.execute(AUDIT, [id]).unwrap();
        }
        let copies = [
            ("", ""),
            (
                "refs_audit",
                "UPDATE refs_audit SET detail = 'x' WHERE id = 2",
            ),
            ("refs_audit", "DELETE FROM refs_audit WHERE id = 1"),
            ("refs_audit", "DELETE FROM refs_audit WHERE id = 3"),
            (
                "refs_audit",
                "INSERT INTO refs_audit SELECT 4, at_ns, repo, op, ref_name, old_oid, new_oid, outcome, publish, confirmed, detail FROM refs_audit WHERE id = 3",
            ),
            ("strata_gc_gate", "UPDATE strata_gc_gate SET active = 1"),
            (
                "sqlite_sequence",
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('deps_attempts', 7)",
            ),
        ];
        for (i, (table, change)) in copies.into_iter().enumerate() {
            let to = create(&format!("{i}.db"));
            assert!(fill(&from, &to, &|| false).unwrap());
            to.execute_batch(
                "DROP TRIGGER refs_audit_no_update; DROP TRIGGER refs_audit_no_delete",
            )
            .unwrap();
            to.execute_batch(change).unwrap();
            match compare(&from, &to, &|| false) {
                Ok(same) => assert!(same && table.is_empty(), "missed: {change}"),
                Err(e) => assert_eq!(e.detail.unwrap()["table"], table, "{change}"),
            }
        }
    }
}
