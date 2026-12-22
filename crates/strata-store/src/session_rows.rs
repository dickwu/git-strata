//! The rows of one session: which tables have them, and how a removed
//! session is deleted in small transactions. gc (store.md §5.11) and the
//! archiver (§5.13) both delete this way.

use crate::sql::{Connection, SqlResult, params};

/// Every table with rows of one session, and the column that names it, in
/// an FK-safe order for deletes: v3's move_activity before move_intents,
/// and rebase_pending / rm_attempts before workspaces and sessions.
pub(crate) const SESSION_TABLES: [(&str, &str); 13] = [
    ("session_marks", "session"),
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

/// Holds most of a session's rows, so it is handled one checkpoint at a
/// time. A trigger makes it write-once: an equal row count means equal rows.
pub(crate) const PAGED: &str = "overlay_entries";

/// Its id and its number of entries.
pub(crate) type Checkpoint = (i64, i64);

/// The checkpoints of session `id`, oldest first.
pub(crate) fn checkpoints(c: &Connection, id: &str) -> SqlResult<Vec<Checkpoint>> {
    c.prepare("SELECT id, entries FROM checkpoints WHERE session = ?1 ORDER BY id")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// Split checkpoints into runs of about `batch` rows.
pub(crate) fn runs(all: &[Checkpoint], batch: i64) -> impl Iterator<Item = &[Checkpoint]> {
    let mut rows = 0;
    all.split_inclusive(move |(_, entries)| {
        rows += entries + 1;
        let full = rows >= batch;
        if full {
            rows = 0;
        }
        full
    })
}

/// What one [`delete_some`] deleted.
#[derive(Default)]
pub(crate) struct Deleted {
    pub(crate) entries: u64,
    pub(crate) checkpoints: u64,
    /// Nothing of the session is left.
    pub(crate) all: bool,
}

/// Delete the oldest checkpoints of session `id`, about `batch` rows; with
/// the last of them goes everything else. A checkpoint goes as a whole, so
/// what is left of the session can be read, and archived.
pub(crate) fn delete_some(c: &Connection, id: &str, batch: i64) -> SqlResult<Deleted> {
    let all = checkpoints(c, id)?;
    let run = runs(&all, batch).next().unwrap_or_default();
    match run.last() {
        Some((upto, _)) if run.len() < all.len() => {
            let delete = |table: &str, key: &str| {
                let q = format!("DELETE FROM {table} WHERE session = ?1 AND {key} <= ?2");
                c.execute(&q, params![id, upto])
            };
            Ok(Deleted {
                entries: delete(PAGED, "checkpoint")? as u64,
                checkpoints: delete("checkpoints", "id")? as u64,
                all: false,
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
