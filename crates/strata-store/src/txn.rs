//! The write-transaction helper (store.md §5.1, §6.4): L2, `BEGIN IMMEDIATE`,
//! commit classification and writer poisoning; store-assigned sequence numbers.

use std::sync::atomic::Ordering;

use crate::sql::{Connection, OptionalExtension};
use serde_json::json;
use strata_types::Code;

use crate::errors::{NOT_WRITTEN, UNCERTAIN, err, poisoned, read_only_handle, sql, too_large};
use crate::seams::Seam;
use crate::{Result, Store};

/// What a write body wants done with its transaction.
pub(crate) enum Tx<T> {
    Commit(T),
    /// Nothing to write (a compare-and-swap that did not match).
    Rollback(T),
}

impl Store {
    /// Write-side precondition: read-only handles first, then poisoning.
    pub(crate) fn writable(&self) -> Result<()> {
        if self.read_only {
            return Err(read_only_handle());
        }
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(poisoned());
        }
        Ok(())
    }

    /// Run `f` in one `BEGIN IMMEDIATE` write transaction under L2.
    /// Statement errors inside `f` roll back (`outcome = not_written`); an
    /// I/O error on COMMIT itself is `Unknown` / `uncertain` and poisons
    /// the writer (§6.4).
    pub(crate) fn write<T>(
        &self,
        op: &str,
        f: impl FnOnce(&Connection) -> Result<Tx<T>>,
    ) -> Result<T> {
        self.writable()?;
        self.writer.waiting.fetch_add(1, Ordering::SeqCst);
        let db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        self.writer.waiting.fetch_sub(1, Ordering::SeqCst);
        // Re-check under L2: another writer may have poisoned us meanwhile.
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(poisoned());
        }
        if !db.is_autocommit() {
            // A previous failure left a transaction open; never build on it.
            let _ = db.execute_batch("ROLLBACK");
        }
        let _hold = self.writer.hold(op);
        db.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| sql(e, op, NOT_WRITTEN))?;
        let out = f(&db);
        let v = match out {
            Ok(Tx::Commit(v)) => v,
            Ok(Tx::Rollback(v)) => {
                rollback(&db);
                return Ok(v);
            }
            Err(e) => {
                rollback(&db);
                return Err(e);
            }
        };
        self.seams.pause_if(&Seam::PauseBeforeCommit);
        // CommitSyncFails: the instrumented VFS fails the next WAL xSync.
        #[cfg(feature = "test-seams")]
        let fail = self.seams.hit(&Seam::CommitSyncFails).then(|| {
            let c = crate::vfs::counters(db.path().unwrap_or_default());
            c.fail_next.store(true, Ordering::SeqCst);
            c
        });
        let res = db.execute_batch("COMMIT");
        #[cfg(feature = "test-seams")]
        if let Some(c) = fail {
            c.fail_next.store(false, Ordering::SeqCst);
        }
        match res {
            Ok(()) => {
                self.seams.pause_if(&Seam::PauseAfterCommit);
                self.commits.fetch_add(1, Ordering::SeqCst);
                Ok(v)
            }
            Err(e) => {
                let definite = matches!(
                    &e,
                    turso::Error::Constraint(_)
                        | turso::Error::Busy(_)
                        | turso::Error::BusySnapshot(_)
                );
                if definite {
                    // Deferred FK violation or lock: the engine left the
                    // transaction open and nothing reached the WAL.
                    rollback(&db);
                    Err(sql(e, op, NOT_WRITTEN))
                } else {
                    Err(self.commit_failed(&db, op, e.to_string()))
                }
            }
        }
    }

    /// `write` with the `*_delete_gc_only` triggers open. The
    /// `strata_gc_gate` row (Turso has no app-defined functions, so it
    /// stands in for `strata_gc_active()`) is set inside the transaction and
    /// cleared again before COMMIT, so no other transaction ever sees it on;
    /// a rollback restores it too.
    pub(crate) fn write_deleting<T>(
        &self,
        op: &str,
        f: impl FnOnce(&Connection) -> Result<Tx<T>>,
    ) -> Result<T> {
        let gate = |c: &Connection, active: i64| {
            c.execute("UPDATE strata_gc_gate SET active = ?1", [active])
                .map_err(|e| sql(e, op, NOT_WRITTEN))
        };
        self.write(op, |c| {
            gate(c, 1)?;
            let out = f(c)?;
            if let Tx::Commit(_) = &out {
                gate(c, 0)?;
            }
            Ok(out)
        })
    }

    fn commit_failed(&self, db: &Connection, op: &str, msg: String) -> strata_types::StrataError {
        self.poisoned.store(true, Ordering::SeqCst);
        rollback(db);
        err(
            Code::Unknown,
            format!("COMMIT of {op} failed; whether it reached the disk is unknown: {msg}"),
            json!({ "op": op, "outcome": UNCERTAIN, "reason": "commit_failed", "message": msg }),
        )
    }
}

fn rollback(db: &Connection) {
    if !db.is_autocommit() {
        let _ = db.execute_batch("ROLLBACK");
    }
}

/// The next AUTOINCREMENT value for `table` (never reused, §4.4); at the
/// top of i64 → `TooLarge` with `limit`.
pub(crate) fn next_seq(c: &Connection, table: &str, limit: &str, op: &str) -> Result<i64> {
    let cur: Option<i64> = c
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
            [table],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql(e, op, NOT_WRITTEN))?;
    let max: Option<i64> = c
        .query_row(&format!("SELECT max(id) FROM {table}"), [], |r| r.get(0))
        .map_err(|e| sql(e, op, NOT_WRITTEN))?;
    let top = cur.unwrap_or(0).max(max.unwrap_or(0)).max(0);
    top.checked_add(1).ok_or_else(|| too_large(limit))
}
