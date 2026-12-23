//! The rows of one session: which tables have them, and how a removed
//! session is deleted in small transactions. gc (store.md §5.11) and the
//! archiver (§5.13) both delete this way.

use std::collections::BTreeMap;

use crate::sql::{Connection, SqlResult, params};

/// Every table with rows of one session, and the column that names it, in
/// an FK-safe order for deletes: v3's move_activity before move_intents,
/// rebase_pending / rm_attempts before workspaces and sessions, and
/// references before the lists they name.
pub(crate) const SESSION_TABLES: [(&str, &str); 14] = [
    ("session_marks", "session"),
    (REFS, "session"),
    (PAGED, "session"),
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

/// The tables that only the hot store has, deleted in this order before
/// `SESSION_TABLES`, and which rows of each belong to session `?1`. They are
/// not archived:
///
/// * the merges into the session. Its checkpoints say what came from where. A
///   merge of the session into another one is that one's.
/// * where a fork started. Its own first checkpoint holds that state. The forks
///   of the session name it without a reference, and stay as they are.
/// * its released snapshots. What they name is no longer kept. While one is not
///   released its `snapshot_pins` keep gc and the archiver from the session.
pub(crate) const HOT_TABLES: [(&str, &str); 6] = [
    ("merge_repos", "parent = ?1"),
    ("merges", "parent = ?1"),
    ("fork_repos", "session = ?1"),
    ("forks", "session = ?1"),
    // None of its indexes begins with `session`.
    (
        "snapshot_repos",
        "snapshot IN (SELECT id FROM snapshots WHERE session = ?1)",
    ),
    (SNAPSHOTS, "session = ?1"),
];

/// One row for each snapshot record.
const SNAPSHOTS: &str = "snapshots";

/// Holds most of a session's rows, so it is handled one checkpoint at a
/// time. A trigger makes it write-once: an equal row count means equal rows.
pub(crate) const PAGED: &str = "overlay_entries";

/// The checkpoints that share the entries of another one (overlay_refs.rs).
const REFS: &str = "checkpoint_overlay_refs";

pub(crate) struct Checkpoint {
    pub(crate) id: i64,
    /// Its rows in `PAGED`: none if it shares the list of another one.
    pub(crate) entries: i64,
    /// Every row of it: these, its header and its reference.
    rows: i64,
    /// The last checkpoint that reads its entries: itself, or the newest one
    /// that shares them.
    last_reader: i64,
}

/// The checkpoints of session `id` in the order in which they can be
/// deleted: the oldest first, but one with a shared list just before the last
/// checkpoint that reads it.
pub(crate) fn checkpoints(c: &Connection, id: &str) -> SqlResult<Vec<Checkpoint>> {
    let pairs = |q: &str| -> SqlResult<BTreeMap<i64, i64>> {
        c.prepare(q)?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    };
    let refs = pairs(&format!(
        "SELECT checkpoint, source FROM {REFS} WHERE session = ?1"
    ))?;
    // In the order of the readers: the last one of a list stays.
    let last_reader: BTreeMap<i64, i64> = refs.iter().map(|(cp, source)| (*source, *cp)).collect();
    let headers = pairs("SELECT id, entries FROM checkpoints WHERE session = ?1")?;
    let mut all: Vec<Checkpoint> = headers
        .into_iter()
        .map(|(id, listed)| {
            let shares = refs.contains_key(&id);
            let entries = if shares { 0 } else { listed };
            Checkpoint {
                id,
                entries,
                rows: entries + 1 + i64::from(shares),
                last_reader: last_reader.get(&id).copied().unwrap_or(id),
            }
        })
        .collect();
    all.sort_unstable_by_key(|cp| (cp.last_reader, cp.id));
    Ok(all)
}

/// Split checkpoints into runs of about `batch` rows, each of which can be
/// deleted once those before it are.
pub(crate) fn runs(all: &[Checkpoint], batch: i64) -> impl Iterator<Item = &[Checkpoint]> {
    let mut rows = 0;
    all.split_inclusive(move |cp| {
        rows += cp.rows;
        // A shared list goes with its last reader, which comes next.
        let full = rows >= batch && cp.last_reader == cp.id;
        if full {
            rows = 0;
        }
        full
    })
}

/// What one [`delete_some`] or [`delete_some_hot`] deleted.
#[derive(Default)]
pub(crate) struct Deleted {
    pub(crate) entries: u64,
    pub(crate) checkpoints: u64,
    pub(crate) snapshots: u64,
    /// Nothing of the session is left.
    pub(crate) all: bool,
}

/// Delete the oldest checkpoints of session `id`, about `batch` rows; with
/// the last of them goes everything else. A checkpoint goes as a whole, and
/// one with a shared list not before the last that reads it, so what is left
/// of the session can be read, and archived.
pub(crate) fn delete_some(c: &Connection, id: &str, batch: i64) -> SqlResult<Deleted> {
    let all = checkpoints(c, id)?;
    let run = runs(&all, batch).next().unwrap_or_default();
    match run.last() {
        Some(last) if run.len() < all.len() => {
            let bind = params![id, last.id];
            c.execute(
                &format!("DELETE FROM {REFS} WHERE session = ?1 AND checkpoint <= ?2"),
                bind,
            )?;
            // What a reference still names, a later checkpoint reads.
            let delete = |table: &str, key: &str| {
                let q = format!(
                    "DELETE FROM {table} WHERE session = ?1 AND {key} <= ?2 \
                     AND {key} NOT IN (SELECT source FROM {REFS} WHERE session = ?1)"
                );
                c.execute(&q, bind)
            };
            Ok(Deleted {
                entries: delete(PAGED, "checkpoint")? as u64,
                checkpoints: delete("checkpoints", "id")? as u64,
                ..Deleted::default()
            })
        }
        _ => {
            let mut gone = Deleted {
                all: true,
                ..Deleted::default()
            };
            for (table, key) in SESSION_TABLES {
                let rows =
                    c.execute(&format!("DELETE FROM {table} WHERE {key} = ?1"), [id])? as u64;
                match table {
                    PAGED => gone.entries = rows,
                    "checkpoints" => gone.checkpoints = rows,
                    _ => {}
                }
            }
            Ok(gone)
        }
    }
}

/// [`delete_some`] in the hot store, where a session can also have rows in
/// `HOT_TABLES`: they go first.
pub(crate) fn delete_some_hot(c: &Connection, id: &str, batch: i64) -> SqlResult<Deleted> {
    let mut snapshots = 0;
    for (table, of_session) in HOT_TABLES {
        let rows = c.execute(&format!("DELETE FROM {table} WHERE {of_session}"), [id])?;
        if table == SNAPSHOTS {
            snapshots = rows as u64;
        }
    }
    let gone = delete_some(c, id, batch)?;
    Ok(Deleted { snapshots, ..gone })
}
