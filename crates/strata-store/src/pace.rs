//! How deletes share the writer connection (L2, store.md §5) with all other
//! writes. Only they want it again and again, for minutes, and its mutex is
//! not fair: a thread that locks it again right after its COMMIT keeps the
//! others out. So a delete lets those go first that wait ([`Waiters`]), and
//! does not hold L2 for long ([`Pace`]).

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::Store;
use crate::sql::Connection;

/// Rows in the first transaction of a run, and the fewest in a later one:
/// however few there are, a COMMIT waits for the disk.
const FEWEST: u64 = 1_000;
/// The engine holds a whole transaction in memory when it commits.
pub(crate) const MOST: u64 = 10_000;
/// How long a transaction should hold L2.
const TARGET: Duration = Duration::from_millis(100);
/// How long a transaction lets others go first.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long `gc_repo` goes easy on the others like that. On a slow disk it takes
/// several times as long this way, and commands give up on the lock of the
/// repo, which it holds until it is done, after 30 s.
const EASY: Duration = Duration::from_secs(10);

/// The threads that wait for L2, deletes too: `gc_repo` must not lose to the
/// archiver again and again. Only compaction is not counted.
#[derive(Default)]
pub(crate) struct Waiters {
    count: Mutex<usize>,
    none: Condvar,
}

/// One of them, until this is dropped.
pub(crate) struct Waiting<'a>(&'a Waiters);

impl Waiters {
    fn lock(&self) -> MutexGuard<'_, usize> {
        self.count.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn enter(&self) -> Waiting<'_> {
        *self.lock() += 1;
        Waiting(self)
    }

    #[cfg(feature = "test-seams")]
    pub(crate) fn count(&self) -> usize {
        *self.lock()
    }

    /// Wait until there is none, or for `limit`.
    fn let_through(&self, limit: Duration) {
        drop(self.none.wait_timeout_while(self.lock(), limit, |n| *n > 0));
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut count = self.0.lock();
        *count -= 1;
        if *count == 0 {
            self.0.none.notify_all();
        }
    }
}

/// The transactions of one run: a gc, or one session of the archiver.
pub(crate) struct Pace {
    /// How many rows the next one may delete.
    rows: u64,
    /// A test has set `rows`.
    fixed: bool,
    easy: Easy,
    /// How many rows the last one changed, and how long it held L2.
    changed: u64,
    held: Duration,
}

/// How long a run goes easy on the others: it lets them go first for up to
/// `PATIENCE`, and fits its transactions to `TARGET`. After that it takes
/// `MOST` rows at once.
enum Easy {
    Always,
    /// From then on it lets others go first for `TARGET` at most, and never
    /// for longer than its last transaction took: many small ones must not
    /// spend most of their time on that.
    Until(Instant),
    /// It lets nobody go first.
    Never,
}

impl Pace {
    pub(crate) fn new(st: &Store) -> Pace {
        Pace::start(st, FEWEST, Easy::Always)
    }

    /// For the holder of a repo lock.
    pub(crate) fn under_repo_lock(st: &Store) -> Pace {
        Pace::start(st, FEWEST, Easy::Until(Instant::now() + EASY))
    }

    /// For one whose end all others wait for: the holder of L3, which every
    /// put and checkpoint needs, or the daemon before it serves anybody.
    pub(crate) fn hurried(st: &Store) -> Pace {
        Pace::start(st, MOST, Easy::Never)
    }

    fn start(st: &Store, rows: u64, easy: Easy) -> Pace {
        let set = st.seams.batch_rows();
        Pace {
            rows: set.unwrap_or(rows).max(1),
            fixed: set.is_some(),
            easy,
            changed: 0,
            held: Duration::ZERO,
        }
    }

    fn is_easy(&self) -> bool {
        match self.easy {
            Easy::Always => true,
            Easy::Until(end) => Instant::now() < end,
            Easy::Never => false,
        }
    }

    pub(crate) fn rows(&self) -> i64 {
        self.rows as i64
    }

    /// Take what the next transaction may delete off the front of `rest`.
    pub(crate) fn take<'t, T>(&self, rest: &mut &'t [T]) -> Option<&'t [T]> {
        let (now, later) = rest.split_at(rest.len().min(self.rows as usize));
        *rest = later;
        (!now.is_empty()).then_some(now)
    }

    /// How long the next transaction lets others go first.
    fn patience(&self) -> Duration {
        match self.easy {
            Easy::Never => Duration::ZERO,
            _ if self.is_easy() => PATIENCE,
            _ => TARGET.min(self.held),
        }
    }

    /// Before L2 is taken.
    pub(crate) fn yield_to(&self, waiters: &Waiters) {
        waiters.let_through(self.patience());
    }

    /// Run a transaction while L2 is held, and fit the next one to it.
    pub(crate) fn hold<T>(&mut self, db: &Connection, f: impl FnOnce(&Connection) -> T) -> T {
        let (before, begun) = (rows_changed(db), Instant::now());
        let out = f(db);
        self.held = begun.elapsed();
        // Unknown counts as none, so that the next one does not grow.
        let rows = rows_changed(db).zip(before);
        self.changed = rows.map_or(0, |(after, before)| after.saturating_sub(before));
        self.fit();
        out
    }

    fn fit(&mut self) {
        if self.fixed {
            return;
        }
        if !self.is_easy() {
            self.rows = MOST;
            return;
        }
        let slow = self.held > TARGET;
        // One that was quick because it was small says nothing about a full one.
        if self.changed < self.rows && !slow {
            return;
        }
        let fit = u128::from(self.changed) * TARGET.as_nanos() / self.held.as_nanos().max(1);
        self.rows = (fit as u64).clamp(FEWEST, MOST.min(self.rows * 2));
    }
}

/// How many rows `db` has changed since it was opened.
fn rows_changed(db: &Connection) -> Option<u64> {
    db.query_row("SELECT total_changes()", (), |r| r.get(0))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::sql::open_in_memory;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// One whose last transaction changed `changed` rows and held L2 for `held`.
    fn pace(rows: u64, changed: u64, held: Duration) -> Pace {
        Pace {
            rows,
            fixed: false,
            easy: Easy::Always,
            changed,
            held,
        }
    }

    #[test]
    fn a_transaction_is_fitted_to_the_time_the_last_one_took() {
        // Its limit, the rows it changed, how long it took, the next limit.
        let cases = [
            (4_000, 4_000, ms(80), 5_000),
            (4_000, 4_000, ms(100), 4_000),
            (8_000, 8_000, ms(400), 2_000),
            // At most twice as many, 10,000 in all, and never under 1,000.
            (1_000, 1_000, ms(1), 2_000),
            (8_000, 8_000, ms(10), 10_000),
            (8_000, 8_000, ms(60_000), 1_000),
            // There were no more rows: that one was quick proves nothing.
            (4_000, 20, ms(1), 4_000),
            (4_000, 20, ms(300), 1_000),
            // A checkpoint larger than the limit.
            (1_000, 50_000, ms(500), 2_000),
        ];
        for (limit, changed, held, next) in cases {
            let mut p = pace(limit, changed, held);
            p.fit();
            assert_eq!(p.rows(), next, "{changed} of {limit} rows in {held:?}");
        }
        let mut set = Pace {
            fixed: true,
            ..pace(10, 10, ms(1))
        };
        set.fit();
        assert_eq!(set.rows(), 10, "set by a test");
        for easy in [Easy::Until(Instant::now()), Easy::Never] {
            let mut p = Pace {
                easy,
                ..pace(1_000, 1_000, ms(60_000))
            };
            p.fit();
            assert_eq!(p.rows(), 10_000, "no longer easy on others");
        }
    }

    #[test]
    fn a_transaction_is_timed_and_its_rows_are_counted() {
        let c = open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2), (3)")
            .unwrap();
        let mut p = pace(4_000, 0, ms(0));
        p.hold(&c, |c| {
            c.execute_batch("BEGIN; DELETE FROM t WHERE x > 1; COMMIT")
                .unwrap();
            thread::sleep(ms(101));
        });
        assert_eq!(p.changed, 2);
        assert_eq!(p.rows(), 1_000);
    }

    #[test]
    fn a_list_is_taken_in_parts_of_the_current_size() {
        let mut p = pace(2, 0, ms(0));
        let mut rest = &[1, 2, 3, 4, 5, 6][..];
        assert_eq!(p.take(&mut rest), Some(&[1, 2][..]));
        p.rows = 3;
        assert_eq!(p.take(&mut rest), Some(&[3, 4, 5][..]));
        assert_eq!(p.take(&mut rest), Some(&[6][..]));
        assert_eq!(p.take(&mut rest), None);
    }

    #[test]
    fn a_run_goes_on_once_nobody_waits() {
        const LONG: Duration = Duration::from_secs(60);
        let waiters = Waiters::default();
        let (first, second) = (waiters.enter(), waiters.enter());
        let begun = Instant::now();
        thread::scope(|sc| {
            let run = sc.spawn(|| {
                waiters.let_through(LONG);
                waiters.count()
            });
            for waiting in [first, second] {
                thread::sleep(ms(20));
                drop(waiting);
            }
            assert_eq!(run.join().unwrap(), 0);
        });
        assert!(begun.elapsed() < LONG);
    }

    #[test]
    fn a_run_does_not_wait_for_ever() {
        let now = Instant::now();
        // How long the last transaction took, and how long the next one waits.
        let limits = [
            (Easy::Always, ms(1), ms(2_000)),
            (Easy::Until(now + ms(60_000)), ms(1), ms(2_000)),
            (Easy::Until(now), ms(20), ms(20)),
            (Easy::Until(now), ms(5_000), ms(100)),
            (Easy::Never, ms(5_000), ms(0)),
        ];
        let waiters = Waiters::default();
        let _stays = waiters.enter();
        for (easy, held, limit) in limits {
            let p = Pace {
                easy,
                ..pace(1_000, 1_000, held)
            };
            assert_eq!(p.patience(), limit);
            if limit < PATIENCE {
                let begun = Instant::now();
                p.yield_to(&waiters);
                assert!(begun.elapsed() >= limit);
            }
        }
    }
}
