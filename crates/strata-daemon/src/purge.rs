//! The trash purger thread (next-gc): deletes what `gc` staged into
//! `store/trash-purge/`, in bounded steps, holding no repo lock and not the
//! store's gc lock. See `strata_store::Store::purge_step`.
//!
//! Resume: the staged entries are a directory; the thread starts with one
//! pass over it, so a restart carries on where the last daemon stopped.
//!
//! Drain: each step runs under one `drain.background("trash_purge")` pass
//! and the pass is dropped between steps, so a drain waits at most one step
//! (`STEP_ENTRIES` removals, ~0.2 s at 10k unlinks/s). When `background()`
//! refuses (lease, prepare, parking, closing) the thread idles and retries.
//! Mid-step, the pass's `yield_flag()` is the step's stop: once a drain is
//! requested `purge_step` ends at the next entry and the entry stays queued.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use strata_store::PurgeLimit;
use strata_types::Code;

use crate::startup::Core;

/// Filesystem entries removed per step (one drain-bounded, lock-free slice).
pub const STEP_ENTRIES: u64 = 2_000;
/// Purger threads. 0.3.8: three, like du (peilin 2026-12-07). Removal
/// scaled 1.6x with 2 and 2.0x with 4 threads (release, 200k small files);
/// each step still takes only entries no other thread has claimed.
pub const PURGE_THREADS: usize = 3;
/// The queue is looked at least this often even when nobody kicked.
const RESCAN: Duration = Duration::from_secs(60);
/// Pause between steps of one backlog: other disk users get a turn.
const BETWEEN_STEPS: Duration = Duration::from_millis(5);

#[derive(Default)]
pub struct Purger {
    kicked: Mutex<bool>,
    cv: Condvar,
    steps: AtomicU64,
}

impl Purger {
    /// Something was staged: wake the thread.
    pub fn kick(&self) {
        *self.kicked.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.cv.notify_all();
    }

    /// Wait up to `dur`; `true` when kicked.
    fn wait(&self, dur: Duration) -> bool {
        let mut k = self.kicked.lock().unwrap_or_else(|p| p.into_inner());
        if !*k {
            k = self
                .cv
                .wait_timeout(k, dur)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        std::mem::take(&mut *k)
    }
}

/// `daemon_status.purge` (FEATURES `gc.purge`): what is queued and what the
/// purger has removed since the daemon started.
pub fn status(core: &Core) -> Value {
    match core.store.purge_progress() {
        Ok(p) => {
            let mut v = serde_json::to_value(&p).unwrap_or(Value::Null);
            v["steps"] = json!(core.purger.steps.load(Ordering::Relaxed));
            v
        }
        Err(e) => json!({ "error": e.message }),
    }
}

/// One worker: steps until the queue is empty (or only claimed or stuck
/// entries are left) or `stop`. Each step is its own background pass.
fn work(core: &Core, stop: &(dyn Fn() -> bool + Sync)) {
    // Default I/O and QoS priority, set per thread (0.3.8): at utility
    // priority 1,789 staged entries made no visible progress for an hour on
    // a busy volume.
    crate::du::worker_io();
    loop {
        if stop() {
            return;
        }
        let Some(pass) = core.drain.background("trash_purge") else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // True while a drain is requested; the step ends at the next entry.
        let drain_yield = pass.yield_flag();
        let yielding = || stop() || drain_yield.load(Ordering::SeqCst);
        let step = catch_unwind(AssertUnwindSafe(|| {
            core.store.purge_step(PurgeLimit {
                max_removed: STEP_ENTRIES,
                stop: Some(&yielding),
                retry_stuck: false,
            })
        }));
        drop(pass);
        core.purger.steps.fetch_add(1, Ordering::Relaxed);
        match step {
            Ok(Ok(s)) if s.halted => std::thread::sleep(BETWEEN_STEPS),
            // Everything left is claimed by the other threads: stay available
            // (entries gc stages meanwhile are listed on the next step)
            // instead of leaving the round, which the coordinator only ends
            // when every thread has (Codex du-speed r1 #3).
            Ok(Ok(s)) if s.remaining > 0 => std::thread::sleep(Duration::from_millis(100)),
            Ok(Ok(_)) => break,
            Ok(Err(e)) if e.code == Code::Busy => std::thread::sleep(Duration::from_millis(100)),
            Ok(Err(e)) => {
                tracing::warn!(error = %e.message, "the trash purger stopped this round");
                break;
            }
            Err(_) => {
                tracing::warn!("the trash purger panicked");
                break;
            }
        }
    }
}

/// The thread body; returns when `stop` says so. Never panics out: a
/// panicking step is logged and the thread carries on.
pub fn run(core: &Core, stop: &(dyn Fn() -> bool + Sync)) {
    crate::du::worker_io();
    // The first pass is the resume of whatever the last daemon left.
    let mut due = true;
    let mut last = Instant::now();
    loop {
        if stop() {
            return;
        }
        if !due {
            due = core.purger.wait(Duration::from_millis(200)) || last.elapsed() >= RESCAN;
            if !due {
                continue;
            }
        }
        std::thread::scope(|s| {
            // The calling thread is one of the PURGE_THREADS.
            for _ in 1..PURGE_THREADS {
                s.spawn(|| work(core, stop));
            }
            work(core, stop);
        });
        due = false;
        last = Instant::now();
    }
}
