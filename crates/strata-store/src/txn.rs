//! The write-transaction helper (store.md §5.1, §6.4): L2, `BEGIN IMMEDIATE`,
//! commit classification and writer poisoning; store-assigned sequence numbers.

use std::sync::MutexGuard;
use std::sync::atomic::Ordering;

use crate::sql::{Connection, OptionalExtension};
use serde_json::json;
use strata_types::Code;
use strata_types::stage::{self, Stage};

use crate::errors::{NOT_WRITTEN, UNCERTAIN, err, poisoned, read_only_handle, sql, too_large};
use crate::open::pin;
use crate::pace::Pace;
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

    /// L2, with its connection ready for a new transaction.
    fn lock_writer(&self) -> Result<MutexGuard<'_, Connection>> {
        self.writable()?;
        self.writer.waiting.fetch_add(1, Ordering::SeqCst);
        let waiting = self.waiters.enter();
        let db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        drop(waiting);
        self.writer.waiting.fetch_sub(1, Ordering::SeqCst);
        // Re-check under L2: another writer may have poisoned us meanwhile.
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(poisoned());
        }
        // A previous failure may have left a transaction open; never build on it.
        rollback(&db);
        Ok(db)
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
        let _stage = stage::start(Stage::StoreTx);
        let db = self.lock_writer()?;
        self.write_on(&db, op, f)
    }

    fn write_on<T>(
        &self,
        db: &Connection,
        op: &str,
        f: impl FnOnce(&Connection) -> Result<Tx<T>>,
    ) -> Result<T> {
        let _hold = self.writer.hold(op);
        db.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| sql(e, op, NOT_WRITTEN))?;
        let out = f(db);
        let v = match out {
            Ok(Tx::Commit(v)) => v,
            Ok(Tx::Rollback(v)) => {
                rollback(db);
                return Ok(v);
            }
            Err(e) => {
                rollback(db);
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
                    rollback(db);
                    Err(sql(e, op, NOT_WRITTEN))
                } else {
                    Err(self.commit_failed(db, op, e.to_string()))
                }
            }
        }
    }

    /// `f` under L2, once those that wait for it had their turn.
    fn paced<T>(&self, pace: &mut Pace, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let _stage = stage::start(Stage::StoreTx);
        pace.yield_to(&self.waiters);
        let db = self.lock_writer()?;
        pace.hold(&db, f)
    }

    /// `write` with the `*_delete_gc_only` triggers open.
    pub(crate) fn write_deleting<T>(
        &self,
        op: &str,
        pace: &mut Pace,
        f: impl FnOnce(&Connection) -> Result<Tx<T>>,
    ) -> Result<T> {
        self.paced(pace, |db| self.write_on(db, op, |c| with_gc_gate(c, op, f)))
    }

    /// `write_deleting` without the engine's foreign-key checks. For a deleted
    /// row the engine looks for rows that refer to it, and without an index on
    /// exactly the columns of the foreign key it reads the whole table. So `f`
    /// has to delete every such row itself, or see that there is none.
    pub(crate) fn write_deleting_no_fk<T>(
        &self,
        op: &str,
        pace: &mut Pace,
        f: impl FnOnce(&Connection) -> Result<Tx<T>>,
    ) -> Result<T> {
        self.paced(pace, |db| {
            let _off = ForeignKeysOff::new(self, db, op)?;
            self.write_on(db, op, |c| with_gc_gate(c, op, f))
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

/// `f` with the `*_delete_gc_only` triggers open. The `strata_gc_gate` row
/// (Turso has no app-defined functions, so it stands in for
/// `strata_gc_active()`) is set inside the transaction and cleared again
/// before COMMIT, so no other transaction ever sees it on; a rollback
/// restores it too.
fn with_gc_gate<T>(
    c: &Connection,
    op: &str,
    f: impl FnOnce(&Connection) -> Result<Tx<T>>,
) -> Result<Tx<T>> {
    let gate = |active: i64| {
        c.execute("UPDATE strata_gc_gate SET active = ?1", [active])
            .map_err(|e| sql(e, op, NOT_WRITTEN))
    };
    gate(1)?;
    let out = f(c)?;
    if let Tx::Commit(_) = &out {
        gate(0)?;
    }
    Ok(out)
}

/// `foreign_keys = 0` on the writer connection until this is dropped, however
/// that comes about.
struct ForeignKeysOff<'a> {
    st: &'a Store,
    db: &'a Connection,
}

impl<'a> ForeignKeysOff<'a> {
    fn new(st: &'a Store, db: &'a Connection, op: &str) -> Result<Self> {
        // Built first, so that a pragma that fails half way is undone too.
        let off = ForeignKeysOff { st, db };
        pin(db, "foreign_keys", "0", "0", op)?;
        Ok(off)
    }
}

impl Drop for ForeignKeysOff<'_> {
    fn drop(&mut self) {
        // Inside a transaction the engine ignores the pragma.
        rollback(self.db);
        if self.st.seams.hit(&Seam::ForeignKeysStayOff) {
            let _ = self.db.execute_batch("BEGIN");
        }
        if pin(self.db, "foreign_keys", "1", "1", "foreign_keys").is_err() {
            // Nobody may write without the checks by accident.
            self.st.poisoned.store(true, Ordering::SeqCst);
        }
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

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Barrier;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let st = Store::open(&dir.path().join("strata"), &[]).unwrap();
        (dir, st)
    }

    #[test]
    fn the_checks_are_off_for_one_delete_however_it_ends() {
        let (_dir, st) = store();
        let delete = |end: fn(i64) -> Tx<i64>| {
            st.write_deleting_no_fk("t", &mut Pace::new(&st), |c| {
                c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                    .map(end)
                    .map_err(|e| sql(e, "t", NOT_WRITTEN))
            })
            .unwrap()
        };
        let back_on = |after: &str| {
            let now = st.debug_pragma(true, "foreign_keys").unwrap();
            assert_eq!(now, "1", "after {after}");
        };
        let no_session = "INSERT INTO rm_attempts VALUES ('s-nosession', 1, 'refused', '{}')";
        let enforced = |after: &str| {
            back_on(after);
            let e = st
                .write("t", |c| {
                    c.execute(no_session, ())
                        .map_err(|e| sql(e, "t", NOT_WRITTEN))?;
                    Ok(Tx::Commit(()))
                })
                .unwrap_err();
            assert!(e.message.contains("FOREIGN KEY"), "after {after}: {e:?}");
        };

        assert_eq!(delete(Tx::Commit), 0);
        enforced("a commit");
        assert_eq!(delete(Tx::Rollback), 0);
        enforced("a rollback");
        st.write_deleting_no_fk::<()>("t", &mut Pace::new(&st), |_| Err(too_large("t")))
            .unwrap_err();
        enforced("an error");
        catch_unwind(AssertUnwindSafe(|| {
            st.write_deleting_no_fk::<()>("t", &mut Pace::new(&st), |_| panic!("in a delete"))
        }))
        .unwrap_err();
        enforced("a panic");
        // This one leaves its transaction open, and in there the engine
        // ignores the pragma.
        catch_unwind(AssertUnwindSafe(|| {
            st.write::<()>("t", |_| panic!("in a write"))
        }))
        .unwrap_err();
        assert_eq!(delete(Tx::Commit), 0);
        enforced("a transaction that was left open");

        st.seams.arm(Seam::CommitSyncFails);
        st.write_deleting_no_fk("t", &mut Pace::new(&st), |_| Ok(Tx::Commit(())))
            .unwrap_err();
        assert!(st.is_poisoned());
        back_on("a COMMIT that failed");
    }

    #[test]
    fn nobody_writes_once_the_checks_stay_off() {
        let (_dir, st) = store();
        st.seams.arm(Seam::ForeignKeysStayOff);
        st.write_deleting_no_fk("t", &mut Pace::new(&st), |_| Ok(Tx::Commit(())))
            .unwrap();
        let e = st.write("t", |_| Ok(Tx::Commit(()))).unwrap_err();
        assert_eq!(e.detail.unwrap()["reason"], "poisoned");
    }

    #[test]
    fn both_kinds_of_delete_let_others_go_first() {
        let (_dir, st) = store();
        let waiting = |_: &Connection| Ok(Tx::Rollback(st.waiters.count()));
        let lets_others_go_first = |delete: &(dyn Fn(&mut Pace) -> Result<usize> + Sync)| {
            let other = st.waiters.enter();
            let called = Barrier::new(2);
            thread::scope(|sc| {
                let delete = sc.spawn(|| {
                    called.wait();
                    delete(&mut Pace::new(&st)).unwrap()
                });
                let begun = Instant::now();
                called.wait();
                thread::sleep(Duration::from_millis(50));
                drop(other);
                // If this thread was held up, the delete has rightly given up.
                let in_time = begun.elapsed() < Duration::from_secs(2);
                assert!(delete.join().unwrap() == 0 || !in_time);
            });
        };
        lets_others_go_first(&|pace| st.write_deleting("t", pace, waiting));
        lets_others_go_first(&|pace| st.write_deleting_no_fk("t", pace, waiting));
    }

    #[test]
    fn whoever_waits_for_the_writer_is_counted() {
        let (_dir, st) = store();
        let wait_for = |n: usize| {
            let begun = Instant::now();
            while st.waiters.count() != n {
                assert!(begun.elapsed() < Duration::from_secs(60), "never {n}");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let nothing = |_: &Connection| Ok(Tx::Commit(()));
        let busy = st.db.lock().unwrap();
        thread::scope(|sc| {
            sc.spawn(|| {
                st.write_deleting("t", &mut Pace::new(&st), nothing)
                    .unwrap()
            });
            wait_for(1);
            sc.spawn(|| st.write("t", nothing).unwrap());
            wait_for(2);
            drop(busy);
        });
        assert_eq!(st.waiters.count(), 0);
    }
}
