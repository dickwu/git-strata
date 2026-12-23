//! Test seams (store.md §3 `Seam`, `SyncCounts`). The state lives in every
//! `Store`; only `feature = "test-seams"` exposes `arm` and friends, so in a
//! release build nothing is ever armed.
#![allow(dead_code)]

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// See store.md §3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seam {
    BlobRenameFails {
        errno: i32,
    },
    /// Next put of new content: the barrier on its directory fails, after the
    /// rename.
    DirBarrierFails {
        errno: i32,
    },
    TempNameTaken,
    InitBeforeRename,
    AfterCheckpointRow,
    CommitSyncFails,
    /// `foreign_keys` cannot be switched on again after a delete without it.
    ForeignKeysStayOff,
    PauseBeforeCommit,
    /// Stop with the next COMMIT done and not yet counted.
    PauseAfterCommit,
    PauseInPut,
    GcStopAfterRetire {
        n: u64,
    },
    GcUnlinkFails {
        errno: i32,
    },
    AgeFloor {
        secs: u64,
    },
    ScrubBudget {
        bytes: u64,
    },
    RetirePrepFails {
        errno: i32,
    },
    GcBatchRows {
        rows: u64,
    },
    GcPauseBeforeRows,
    GcPauseAfterBatch {
        n: u64,
    },
    /// Next open: the schema migration fails after its statements, before COMMIT.
    MigrateFailsBeforeCommit,
    /// Next open: the instrumented VFS fails the migration COMMIT's WAL sync.
    MigrateCommitSyncFails,
    /// Next open: `process::abort()` right after the migration COMMIT.
    MigrateAbortAfterCommit,
    /// Stop in the next `Store::read`, with its reader out of the pool.
    PauseInRead,
    /// Stop once the compacted copy is written and checked.
    CompactPauseAfterCopy,
    /// Stop in the exchange, with writers and readers held back.
    CompactPauseInExchange,
    /// `process::abort()` in the exchange after step `n` (compact.rs).
    CompactAbortAfter {
        n: u32,
    },
    /// The next opening of the file after the exchange fails.
    CompactReopenFails,
    /// Panic in the exchange, with the writer connection closed.
    CompactPanics,
    /// `process::abort()` with a session copied to its shard, not deleted.
    ArchiveAbortBeforeDelete,
    /// Stop with a session copied to its shard, not deleted.
    ArchivePauseBeforeDelete,
}

/// See store.md §3.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncCounts {
    pub wal_full: u64,
    pub wal_normal: u64,
    pub blob_barriers: u64,
    pub dir_barriers: u64,
}

/// How long a thread is held at a pause, and how long a test waits for one.
/// A test that has failed ends only once its scoped threads have ended, so
/// neither may wait for good.
const PAUSE_LIMIT: Duration = Duration::from_secs(300);

#[derive(Default)]
struct State {
    armed: Vec<Seam>,
    age_floor: Option<u64>,
    scrub_budget: Option<u64>,
    batch_rows: Option<u64>,
    paused: bool,
    released: bool,
}

#[derive(Default)]
pub(crate) struct Seams {
    state: Mutex<State>,
    cv: Condvar,
    pub(crate) blob_barriers: AtomicU64,
    pub(crate) dir_barriers: AtomicU64,
}

thread_local! {
    /// Seams for the next `Store::open` on this thread (a store being created
    /// has no `Store` to arm yet).
    static NEXT_OPEN: RefCell<Vec<Seam>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn arm_next_open(s: Seam) {
    NEXT_OPEN.with(|v| v.borrow_mut().push(s));
}

pub(crate) fn take_next_open(want: &Seam) -> bool {
    NEXT_OPEN.with(|v| {
        let mut v = v.borrow_mut();
        if let Some(i) = v.iter().position(|s| s == want) {
            v.remove(i);
            true
        } else {
            false
        }
    })
}

impl Seams {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn arm(&self, s: Seam) {
        let mut st = self.lock();
        match s {
            Seam::AgeFloor { secs } => st.age_floor = Some(secs),
            Seam::ScrubBudget { bytes } => st.scrub_budget = Some(bytes),
            Seam::GcBatchRows { rows } => st.batch_rows = Some(rows),
            other => st.armed.push(other),
        }
    }

    /// Take (disarm) the first armed seam matching `f`.
    pub(crate) fn take<T>(&self, f: impl Fn(&Seam) -> Option<T>) -> Option<T> {
        let mut st = self.lock();
        let i = st.armed.iter().position(|s| f(s).is_some())?;
        let s = st.armed.remove(i);
        f(&s)
    }

    pub(crate) fn hit(&self, want: &Seam) -> bool {
        self.take(|s| (s == want).then_some(())).is_some()
    }

    /// Whether a seam matching `f` is armed (without taking it).
    pub(crate) fn peek(&self, f: impl Fn(&Seam) -> bool) -> bool {
        self.lock().armed.iter().any(f)
    }

    /// Stop here until `release` when `want` is armed.
    pub(crate) fn pause_if(&self, want: &Seam) {
        if !self.hit(want) {
            return;
        }
        self.pause();
    }

    pub(crate) fn pause(&self) {
        let mut st = self.lock();
        st.paused = true;
        st.released = false;
        self.cv.notify_all();
        let (mut st, _) = self
            .cv
            .wait_timeout_while(st, PAUSE_LIMIT, |st| !st.released)
            .unwrap_or_else(|p| p.into_inner());
        let released = std::mem::take(&mut st.released);
        st.paused = false;
        drop(st);
        assert!(released, "nobody released a pause in the store");
    }

    pub(crate) fn wait_paused(&self) {
        let (st, _) = self
            .cv
            .wait_timeout_while(self.lock(), PAUSE_LIMIT, |st| !st.paused)
            .unwrap_or_else(|p| p.into_inner());
        let paused = st.paused;
        drop(st);
        assert!(paused, "timed out waiting for a pause in the store");
    }

    /// Ends the pause here and not when the paused thread wakes up, so that a
    /// `wait_paused` after it waits for the next pause.
    pub(crate) fn release(&self) {
        let mut st = self.lock();
        st.paused = false;
        st.released = true;
        self.cv.notify_all();
    }

    pub(crate) fn age_floor(&self) -> Option<u64> {
        self.lock().age_floor
    }

    pub(crate) fn scrub_budget(&self) -> Option<u64> {
        self.lock().scrub_budget
    }

    pub(crate) fn batch_rows(&self) -> Option<u64> {
        self.lock().batch_rows
    }

    pub(crate) fn counts(&self) -> SyncCounts {
        SyncCounts {
            wal_full: 0,
            wal_normal: 0,
            blob_barriers: self.blob_barriers.load(Ordering::SeqCst),
            dir_barriers: self.dir_barriers.load(Ordering::SeqCst),
        }
    }
}
