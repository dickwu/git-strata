//! A checkpoint that shares the entry list of an earlier one (store.md
//! §4.4d).
//!
//! An agent records a checkpoint for every tool call, and most calls leave
//! the overlay as it was. Such a checkpoint has a header of its own (id, time,
//! reason, entry count) and one `checkpoint_overlay_refs` row instead of
//! another copy of the list. That row names the checkpoint that has the list,
//! never another reference, so a reader takes one step. Both are of the same
//! session, repo and base generation, and rows only go with their whole
//! session (gc, archive), so a shared list outlives its references.
//!
//! Every reader of entries goes through [`source`].

use serde_json::json;
use strata_types::{Code, OverlayEntry, StrataError};

use crate::Result;
use crate::checkpoints::{entries_at, entries_mismatch};
use crate::errors::{err, sql_read};
use crate::rm_state::user_version;
use crate::sql::{Connection, OptionalExtension, SqlResult, params};

/// The schema version that has the table. In an older store (a read-only
/// handle) or archive shard every list is its checkpoint's own.
const V9: i64 = 9;

/// Reference `r` leads in one step to a checkpoint that can have its list.
const SOUND: &str = "EXISTS (SELECT 1 FROM checkpoints a JOIN checkpoints b \
         ON b.session = a.session AND b.repo = a.repo AND b.base_gen = a.base_gen AND b.entries = a.entries \
         WHERE a.session = r.session AND a.id = r.checkpoint AND b.id = r.source) \
     AND NOT EXISTS (SELECT 1 FROM checkpoint_overlay_refs s WHERE s.session = r.session AND s.checkpoint = r.source) \
     AND NOT EXISTS (SELECT 1 FROM overlay_entries e WHERE e.session = r.session AND e.checkpoint = r.checkpoint)";

fn unsound(session: &str, checkpoint: i64, source: i64) -> StrataError {
    err(
        Code::Corrupt,
        format!(
            "checkpoint {checkpoint} of {session} refers to the entries of {source}, which cannot be its own"
        ),
        json!({ "reason": "overlay_ref", "session": session, "checkpoint": checkpoint, "source": source }),
    )
}

/// The checkpoint whose `overlay_entries` rows are the list of checkpoint
/// `id`: `id` itself, or the one its reference names.
pub(crate) fn source(c: &Connection, session: &str, id: i64) -> Result<i64> {
    if user_version(c)? < V9 {
        return Ok(id);
    }
    let found: Option<(i64, bool)> = c
        .query_row(
            &format!(
                "SELECT r.source, {SOUND} FROM checkpoint_overlay_refs r \
                 WHERE r.session = ?1 AND r.checkpoint = ?2"
            ),
            params![session, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_read)?;
    match found {
        None => Ok(id),
        Some((source, true)) => Ok(source),
        Some((source, false)) => Err(unsound(session, id, source)),
    }
}

/// The checkpoint a new one with `entries` can share a list with: the newest
/// of its workspace, or the one that shares with, when it has the same base
/// generation and equal entries, every column of them.
pub(crate) fn reusable(
    c: &Connection,
    session: &str,
    repo: &str,
    base_gen: i64,
    entries: &[OverlayEntry],
) -> Result<Option<i64>> {
    if entries.is_empty() {
        return Ok(None);
    }
    let newest: Option<i64> = c
        .query_row(
            "SELECT id FROM (SELECT id, base_gen, entries FROM checkpoints \
                             WHERE session = ?1 AND repo = ?2 ORDER BY id DESC LIMIT 1) \
             WHERE base_gen = ?3 AND entries = ?4",
            params![session, repo, base_gen, entries.len() as i64],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_read)?;
    let Some(newest) = newest else {
        return Ok(None);
    };
    let at = source(c, session, newest)?;
    let have = entries_at(c, session, at)?;
    let mut want: Vec<&OverlayEntry> = entries.iter().collect();
    want.sort_unstable_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
    Ok(have.iter().eq(want).then_some(at))
}

/// Make checkpoint `id`, just recorded, share the list of `source`.
pub(crate) fn share(c: &Connection, session: &str, id: i64, source: i64) -> SqlResult<()> {
    c.execute(
        "INSERT INTO checkpoint_overlay_refs (session, checkpoint, source) VALUES (?1, ?2, ?3)",
        params![session, id, source],
    )?;
    Ok(())
}

/// Every reference is sound, and every shared list is whole.
pub(crate) fn verify(c: &Connection) -> Result<()> {
    if user_version(c)? < V9 {
        return Ok(());
    }
    let bad: Option<(String, i64, i64)> = c
        .query_row(
            &format!(
                "SELECT r.session, r.checkpoint, r.source FROM checkpoint_overlay_refs r \
                 WHERE NOT ({SOUND}) LIMIT 1"
            ),
            (),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(sql_read)?;
    if let Some((session, checkpoint, source)) = bad {
        return Err(unsound(&session, checkpoint, source));
    }
    // Each list is counted once, however many share it.
    let bad: Option<(String, i64, i64, i64)> = c
        .query_row(
            "SELECT session, source, entries, found FROM \
               (SELECT s.session, s.source, k.entries, \
                       (SELECT COUNT(*) FROM overlay_entries e \
                        WHERE e.session = s.session AND e.checkpoint = s.source) AS found \
                FROM (SELECT DISTINCT session, source FROM checkpoint_overlay_refs) s \
                JOIN checkpoints k ON k.session = s.session AND k.id = s.source) \
             WHERE found <> entries LIMIT 1",
            (),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(sql_read)?;
    if let Some((session, source, expected, found)) = bad {
        return Err(entries_mismatch(&session, source, expected, found));
    }
    Ok(())
}
