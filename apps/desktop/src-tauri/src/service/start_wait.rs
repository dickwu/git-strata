//! How long Start, Restart, Move, Setup and an update wait for a daemon they
//! started.
//!
//! The daemon binds its socket first and answers `starting` until it has
//! opened, checked and migrated its store, which can take minutes. Such a
//! daemon is working, so only the time without that answer uses up a wait's
//! budget.

use std::time::{Duration, Instant};

/// The longest wait on a daemon that keeps answering `starting`: the app
/// never holds the lifecycle lock longer than this for it.
pub const STARTING_CAP: Duration = Duration::from_secs(10 * 60);

/// What a wait has used of its budget and its cap, as of its last reading.
#[derive(Clone, Copy, Debug)]
pub struct StartWait {
    budget: Duration,
    cap: Duration,
    /// The last reading.
    mark: Instant,
    /// Time without a `starting` answer. Counts against `budget`.
    spent: Duration,
    /// The whole wait. Counts against `cap`.
    total: Duration,
    /// Time before `mark` that the next reading judges.
    unread: Duration,
}

impl StartWait {
    pub fn new(now: Instant, budget: Duration, cap: Duration) -> Self {
        Self {
            budget,
            cap,
            mark: now,
            spent: Duration::ZERO,
            total: Duration::ZERO,
            unread: Duration::ZERO,
        }
    }

    /// Go on with the wait of an app that has quit since: `spent` of its
    /// budget is gone, and nobody has read the daemon for `unread`.
    pub fn resume(self, spent: Duration, unread: Duration) -> Self {
        Self {
            spent,
            unread,
            ..self
        }
    }

    /// A reading of the daemon at `now`. The time since the previous one is
    /// free when this one is `starting`.
    pub fn read(&mut self, now: Instant, starting: bool) {
        let since = self.unread + now.saturating_duration_since(self.mark);
        self.unread = Duration::ZERO;
        self.mark = now;
        self.total += since;
        if !starting {
            self.spent += since;
        }
    }

    /// Leave the time up to `now` out of this wait.
    pub fn skip(&mut self, now: Instant) {
        self.mark = now;
    }

    pub fn spent(&self) -> Duration {
        self.spent
    }

    /// Time left after the last reading.
    pub fn left(&self) -> Duration {
        self.budget_left().min(self.cap_left())
    }

    pub fn deadline(&self) -> Instant {
        self.mark + self.left()
    }

    /// The cap ends this wait, not the budget: the daemon answered `starting`
    /// for most of it and has not been silent long enough to have failed.
    pub fn capped(&self) -> bool {
        self.cap_left() < self.budget_left()
    }

    fn budget_left(&self) -> Duration {
        self.budget.saturating_sub(self.spent)
    }

    fn cap_left(&self) -> Duration {
        self.cap.saturating_sub(self.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Readings as (seconds since the previous one, `starting`).
    fn wait(readings: &[(u64, bool)]) -> StartWait {
        let mut now = Instant::now();
        let mut wait = StartWait::new(now, secs(150), STARTING_CAP);
        for (since, starting) in readings {
            now += secs(*since);
            wait.read(now, *starting);
            assert_eq!(wait.deadline(), now + wait.left());
        }
        wait
    }

    #[test]
    fn only_time_without_a_starting_answer_uses_up_the_budget() {
        // Down until the socket is there, then 400 s of migration.
        let slow = wait(&[(10, false), (200, true), (200, true)]);
        assert_eq!(slow.left(), secs(140));
        assert!(!slow.capped());

        let silent = wait(&[(100, false), (50, false)]);
        assert_eq!(silent.left(), Duration::ZERO);
        assert!(!silent.capped(), "no answer is a failure");

        // A daemon that crashes in every start: the answers are free, but do
        // not give the budget back.
        let crashing = wait(&[(1, true), (100, false), (1, true), (50, false)]);
        assert_eq!(crashing.left(), Duration::ZERO);
        assert!(!crashing.capped());
    }

    #[test]
    fn the_cap_ends_a_wait_on_a_daemon_that_keeps_starting() {
        let near = wait(&[(10, false), (500, true)]);
        assert_eq!(near.left(), secs(90));
        assert!(near.capped());

        let end = wait(&[(10, false), (590, true)]);
        assert_eq!(end.left(), Duration::ZERO);
        assert!(end.capped());

        // The last seconds were silent: too short to call it a failure.
        assert!(wait(&[(590, true), (10, false)]).capped());
        // Silence after the cap still uses up the budget.
        assert!(!wait(&[(600, true), (150, false)]).capped());
    }

    #[test]
    fn the_first_reading_judges_the_time_before_a_resumed_wait() {
        let now = Instant::now();
        let resumed = StartWait::new(now, secs(150), STARTING_CAP).resume(secs(20), secs(400));

        let mut starting = resumed;
        starting.read(now, true);
        assert_eq!((starting.spent(), starting.left()), (secs(20), secs(130)));

        let mut silent = resumed;
        silent.read(now, false);
        assert_eq!((silent.spent(), silent.left()), (secs(420), secs(0)));
        assert!(!silent.capped());
    }

    #[test]
    fn skipped_time_counts_against_neither() {
        let now = Instant::now();
        let mut wait = StartWait::new(now, secs(150), STARTING_CAP);
        wait.skip(now + secs(1_000));
        wait.read(now + secs(1_010), false);
        assert_eq!(wait.left(), secs(140));
        assert!(!wait.capped());
    }
}
