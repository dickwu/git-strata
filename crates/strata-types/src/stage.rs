//! Where a piece of work spent its time, by stage (`daemon_status.stages`,
//! daemon.md "Stage timing").
//!
//! A thread with [`StageTimes`] installed adds to them wherever a stage runs
//! ([`start`]); on any other thread that place costs one thread-local read.
//! This module only counts: the daemon installs the counters per request and
//! background pass, and decides what is kept. It can also have a [`Watch`]
//! told of each run of a stage while it happens (`daemon_status.runs`).
//!
//! Stages nest. A scan's time includes the hashing and the git commands it
//! waited for, so the stages of one piece of work do not add up to its
//! elapsed time. Work handed to a thread pool is timed on the thread that
//! waits for it.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What a thread was doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// Waiting for a repo's or a session's lock, also when it was refused.
    LockWait,
    /// An overlay scan of a workspace.
    Scan,
    /// One clone call: a file, or a whole tree at once.
    Clone,
    /// Hashing file contents.
    Hash,
    /// A store write transaction, the wait for the writer included.
    StoreTx,
    /// One configured publish check.
    Check,
    /// One git subprocess.
    GitOp,
}

impl Stage {
    /// Every stage, in the order reports list them.
    pub const ALL: [Stage; 7] = [
        Stage::LockWait,
        Stage::Scan,
        Stage::Clone,
        Stage::Hash,
        Stage::StoreTx,
        Stage::Check,
        Stage::GitOp,
    ];

    /// The name on the wire.
    pub fn name(self) -> &'static str {
        match self {
            Stage::LockWait => "lock_wait",
            Stage::Scan => "scan",
            Stage::Clone => "clone",
            Stage::Hash => "hash",
            Stage::StoreTx => "store_tx",
            Stage::Check => "check",
            Stage::GitOp => "git_op",
        }
    }
}

/// How often one stage ran, and for how long.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageTime {
    pub count: u64,
    pub total: Duration,
    /// The longest single run.
    pub max: Duration,
}

#[derive(Default)]
struct Counter {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

/// Told of the single runs of the stages that [`StageTimes`] only adds up.
/// Every call comes from the working thread, so an implementation must not
/// block.
pub trait Watch: Send + Sync {
    /// The piece of work whose stages these are, by the daemon's number.
    fn operation(&self) -> u64;
    /// `stage` begins; `about` says on what, such as a check's command. The
    /// answer is handed back to [`Watch::end`].
    fn begin(&self, stage: Stage, about: Option<&str>) -> Option<u64>;
    fn end(&self, begun: Option<u64>, stage: Stage, about: Option<&str>, took: Duration);
}

/// The stage times of one piece of work, shared by the threads it runs on.
#[derive(Default)]
pub struct StageTimes {
    counters: [Counter; Stage::ALL.len()],
    watch: Option<Arc<dyn Watch>>,
}

impl StageTimes {
    pub fn watched(watch: Option<Arc<dyn Watch>>) -> StageTimes {
        StageTimes {
            watch,
            ..StageTimes::default()
        }
    }

    /// [`Watch::operation`], for work that somebody watches.
    pub fn operation(&self) -> Option<u64> {
        self.watch.as_ref().map(|w| w.operation())
    }

    pub fn add(&self, stage: Stage, took: Duration) {
        let c = &self.counters[stage as usize];
        let ns = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        c.count.fetch_add(1, Ordering::Relaxed);
        c.total_ns.fetch_add(ns, Ordering::Relaxed);
        c.max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    pub fn get(&self, stage: Stage) -> StageTime {
        let c = &self.counters[stage as usize];
        StageTime {
            count: c.count.load(Ordering::Relaxed),
            total: Duration::from_nanos(c.total_ns.load(Ordering::Relaxed)),
            max: Duration::from_nanos(c.max_ns.load(Ordering::Relaxed)),
        }
    }
}

thread_local! {
    static TIMES: RefCell<Option<Arc<StageTimes>>> = const { RefCell::new(None) };
}

/// The counters installed on this thread, to hand to a helper thread that
/// works for the same piece of work.
pub fn current() -> Option<Arc<StageTimes>> {
    TIMES.with(|t| t.borrow().clone())
}

/// Puts back the counters [`enter`] replaced when dropped, also during
/// unwinding. It cannot leave its thread.
pub struct StageScope {
    before: Option<Arc<StageTimes>>,
    _thread: PhantomData<Rc<()>>,
}

/// Install `times` on this thread until the returned scope is dropped
/// (`None`: nothing is counted).
pub fn enter(times: Option<Arc<StageTimes>>) -> StageScope {
    StageScope {
        before: TIMES.with(|t| t.replace(times)),
        _thread: PhantomData,
    }
}

impl Drop for StageScope {
    fn drop(&mut self) {
        TIMES.with(|t| *t.borrow_mut() = self.before.take());
    }
}

/// One run of a stage; it ends when this is dropped, also during unwinding.
#[must_use = "the stage ends when this is dropped"]
pub struct Timer(Option<Run>);

struct Run {
    times: Arc<StageTimes>,
    stage: Stage,
    /// Kept for the watch only.
    about: Option<Box<str>>,
    /// What [`Watch::begin`] answered.
    begun: Option<u64>,
    from: Instant,
}

/// `stage` starts now, on this thread's counters if it has any.
pub fn start(stage: Stage) -> Timer {
    start_on(stage, None)
}

/// [`start`], saying what the stage works on. Whoever watches the work may
/// show `about`, so it holds no secret.
pub fn start_on(stage: Stage, about: Option<&str>) -> Timer {
    Timer(current().map(|times| {
        let begun = times.watch.as_ref().and_then(|w| w.begin(stage, about));
        Run {
            about: about.filter(|_| times.watch.is_some()).map(Box::from),
            times,
            stage,
            begun,
            from: Instant::now(),
        }
    }))
}

impl Drop for Timer {
    fn drop(&mut self) {
        let Some(run) = self.0.take() else { return };
        let took = run.from.elapsed();
        run.times.add(run.stage, took);
        if let Some(watch) = &run.times.watch {
            watch.end(run.begun, run.stage, run.about.as_deref(), took);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lists_every_stage_once_at_its_own_index() {
        for (i, s) in Stage::ALL.into_iter().enumerate() {
            assert_eq!(s as usize, i, "{}", s.name());
        }
        let names: std::collections::BTreeSet<_> = Stage::ALL.iter().map(|s| s.name()).collect();
        assert_eq!(names.len(), Stage::ALL.len());
    }

    #[test]
    fn a_thread_without_counters_records_nothing() {
        assert!(current().is_none());
        drop(start(Stage::Scan));
        assert!(current().is_none());
    }

    #[test]
    fn times_add_up_per_stage_and_keep_the_longest_run() {
        let t = StageTimes::default();
        t.add(Stage::Hash, Duration::from_millis(3));
        t.add(Stage::Hash, Duration::from_millis(9));
        t.add(Stage::Hash, Duration::from_millis(4));
        assert_eq!(
            t.get(Stage::Hash),
            StageTime {
                count: 3,
                total: Duration::from_millis(16),
                max: Duration::from_millis(9),
            }
        );
        assert_eq!(t.get(Stage::Scan), StageTime::default());
    }

    #[test]
    fn scopes_nest_and_a_panicking_stage_is_still_counted() {
        let outer = Arc::new(StageTimes::default());
        let inner = Arc::new(StageTimes::default());
        {
            let _outer = enter(Some(outer.clone()));
            {
                let _inner = enter(Some(inner.clone()));
                drop(start(Stage::Clone));
            }
            let r = std::panic::catch_unwind(|| {
                let _none = enter(None);
                drop(start(Stage::Clone));
                panic!("unwind");
            });
            assert!(r.is_err());
            // The outer counters are back, after a return and after a panic.
            let r = std::panic::catch_unwind(|| {
                let _t = start(Stage::Check);
                panic!("a check that dies");
            });
            assert!(r.is_err());
        }
        assert!(current().is_none());
        assert_eq!(inner.get(Stage::Clone).count, 1);
        assert_eq!(outer.get(Stage::Clone).count, 0);
        assert_eq!(outer.get(Stage::Check).count, 1);
    }

    #[test]
    fn a_watch_hears_of_each_run_as_it_begins_and_ends() {
        #[derive(Default)]
        struct Log(std::sync::Mutex<Vec<String>>);
        impl Watch for Log {
            fn operation(&self) -> u64 {
                7
            }
            fn begin(&self, stage: Stage, about: Option<&str>) -> Option<u64> {
                let mut log = self.0.lock().unwrap();
                log.push(format!("begin {} {about:?}", stage.name()));
                (stage == Stage::Check).then_some(log.len() as u64)
            }
            fn end(&self, begun: Option<u64>, stage: Stage, about: Option<&str>, took: Duration) {
                let slept = took >= Duration::from_millis(5);
                let line = format!("end {begun:?} {} {about:?} {slept}", stage.name());
                self.0.lock().unwrap().push(line);
            }
        }
        let log = Arc::new(Log::default());
        let times = Arc::new(StageTimes::watched(Some(log.clone())));
        assert_eq!(times.operation(), Some(7));
        assert_eq!(StageTimes::default().operation(), None);
        let _scope = enter(Some(times.clone()));
        {
            let _check = start_on(Stage::Check, Some("bun test"));
            std::thread::sleep(Duration::from_millis(5));
            drop(start(Stage::Hash));
        }
        assert_eq!(
            *log.0.lock().unwrap(),
            [
                "begin check Some(\"bun test\")",
                "begin hash None",
                "end None hash None false",
                "end Some(1) check Some(\"bun test\") true",
            ]
        );
        // They are counted as without a watch.
        assert_eq!(times.get(Stage::Check).count, 1);
        assert_eq!(times.get(Stage::Hash).count, 1);
    }

    #[test]
    fn helper_threads_share_the_counters_they_are_handed() {
        let times = Arc::new(StageTimes::default());
        let _scope = enter(Some(times.clone()));
        std::thread::scope(|s| {
            for _ in 0..4 {
                let handed = current();
                s.spawn(move || {
                    let _scope = enter(handed);
                    drop(start(Stage::GitOp));
                });
            }
            // A plain thread counts nothing.
            s.spawn(|| drop(start(Stage::GitOp)));
        });
        assert_eq!(times.get(Stage::GitOp).count, 4);
    }
}
