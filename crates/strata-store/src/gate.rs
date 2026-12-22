//! Who has `store.db` open. Compaction replaces the file, and that is only
//! safe while nobody else holds it: Turso keeps one database object per file
//! per process, and a connection that outlives the exchange would go on
//! reading the old file and keep the new one from being opened.
//!
//! Two gates, because the two kinds of reader are found differently:
//! - [`ReaderGate`] counts the reader connections of this `Store` handle.
//! - [`ReadersLock`] is a flock on `store/READERS`. A read-only handle (the
//!   CLI opens one per command) holds it shared for its life; compaction
//!   takes it exclusive for the exchange. The kernel drops it with the
//!   process, so a killed CLI never blocks anything.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::json;
use strata_apfs::{IoSide, retry_eintr};
use strata_types::Code;

use crate::Result;
use crate::errors::{NOT_WRITTEN, err, io as io_err};

#[derive(Default)]
struct GateState {
    out: usize,
    closed: bool,
}

/// Counts the readers that are out; [`close`](Self::close) keeps new ones
/// waiting for the moment the file is exchanged.
#[derive(Default)]
pub(crate) struct ReaderGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

/// One reader that is out.
pub(crate) struct ReaderPass<'a>(&'a ReaderGate);

/// No reader is out and none gets in until this is dropped.
pub(crate) struct GateClosed<'a>(&'a ReaderGate);

impl ReaderGate {
    fn state(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn enter(&self) -> ReaderPass<'_> {
        let mut st = self.state();
        while st.closed {
            st = self.changed.wait(st).unwrap_or_else(|p| p.into_inner());
        }
        st.out += 1;
        ReaderPass(self)
    }

    /// Close the gate once no reader is out, or give up after `wait`. Readers
    /// still get in meanwhile: a thread that starts a second read inside its
    /// first one must not wait for a gate that waits for that thread.
    pub(crate) fn close(&self, wait: Duration) -> Option<GateClosed<'_>> {
        let deadline = Instant::now() + wait;
        let mut st = self.state();
        while st.out > 0 || st.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            st = self
                .changed
                .wait_timeout(st, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        st.closed = true;
        Some(GateClosed(self))
    }
}

impl Drop for ReaderPass<'_> {
    fn drop(&mut self) {
        self.0.state().out -= 1;
        self.0.changed.notify_all();
    }
}

impl Drop for GateClosed<'_> {
    fn drop(&mut self) {
        self.0.state().closed = false;
        self.0.changed.notify_all();
    }
}

const READERS: &str = "READERS";
/// How long a read-only open waits for an exchange (normally well under 1 s).
const SHARE_WAIT: Duration = Duration::from_secs(10);
pub(crate) const POLL: Duration = Duration::from_millis(10);

/// A held flock on `store/READERS`. Like every lock of the store it is given
/// up by closing it, never by unlocking it. A child that is just being spawned
/// shares the descriptor until its exec, so the lock can outlive this by a
/// moment, and whoever wants it next has to be ready to wait.
pub(crate) struct ReadersLock {
    _file: File,
}

fn open_file(path: &Path) -> io::Result<File> {
    retry_eintr(|| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
    })
}

/// `false`: someone held it in a conflicting mode for all of `wait`.
fn flock_within(f: &File, mode: libc::c_int, wait: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + wait;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), mode | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) if Instant::now() >= deadline => return Ok(false),
            Some(libc::EWOULDBLOCK) => std::thread::sleep(POLL),
            _ => return Err(e),
        }
    }
}

impl ReadersLock {
    /// For a read-only handle, before it opens `store.db`. `None`: this
    /// process may not write in `store/`.
    pub(crate) fn share(store_dir: &Path) -> Result<Option<ReadersLock>> {
        let path = store_dir.join(READERS);
        let fail = |e: io::Error| io_err(&e, IoSide::Write, &path, "open", NOT_WRITTEN);
        let file = match open_file(&path) {
            Ok(f) => f,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(fail(e)),
        };
        if !flock_within(&file, libc::LOCK_SH, SHARE_WAIT).map_err(fail)? {
            return Err(err(
                Code::Busy,
                "the daemon is compacting the store; run the command again",
                json!({ "reason": "store_compacting", "lock": "store-readers", "path": path.to_string_lossy() }),
            ));
        }
        Ok(Some(ReadersLock { _file: file }))
    }

    /// For compaction. `None`: not to be had within `wait`, as a rule because
    /// a read-only handle has the store open.
    pub(crate) fn exclusive(
        store_dir: &Path,
        op: &str,
        wait: Duration,
    ) -> Result<Option<ReadersLock>> {
        let path = store_dir.join(READERS);
        let fail = |e: io::Error| io_err(&e, IoSide::Write, &path, op, NOT_WRITTEN);
        let file = open_file(&path).map_err(fail)?;
        Ok(flock_within(&file, libc::LOCK_EX, wait)
            .map_err(fail)?
            .then_some(ReadersLock { _file: file }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_waits_for_the_last_reader_and_holds_back_new_ones() {
        let gate = ReaderGate::default();
        let first = gate.enter();
        assert!(gate.close(Duration::from_millis(20)).is_none());
        // A nested read gets in while a close is only waiting.
        let nested = gate.enter();
        drop((first, nested));
        let closed = gate
            .close(Duration::from_millis(20))
            .expect("no reader is out");
        std::thread::scope(|s| {
            let late = s.spawn(|| {
                let _pass = gate.enter();
                Instant::now()
            });
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                !late.is_finished(),
                "a reader got in while the gate was closed"
            );
            let opened = Instant::now();
            drop(closed);
            assert!(late.join().unwrap() >= opened);
        });
        assert!(
            gate.close(Duration::ZERO).is_some(),
            "every pass was returned"
        );
    }

    #[test]
    fn a_shared_lock_keeps_compaction_out_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let exclusive = |wait| ReadersLock::exclusive(dir.path(), "t", wait).unwrap();
        let (now, soon) = (Duration::ZERO, Duration::from_secs(10));
        let a = ReadersLock::share(dir.path()).unwrap().expect("writable");
        let b = ReadersLock::share(dir.path()).unwrap().expect("shared");
        assert!(exclusive(now).is_none());
        drop(a);
        assert!(exclusive(now).is_none());
        let x = std::thread::scope(|s| {
            let waiting = s.spawn(|| exclusive(soon));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiting.is_finished(), "a reader still had the store open");
            drop(b);
            waiting.join().unwrap().expect("the last reader is gone")
        });
        assert!(exclusive(now).is_none());
        drop(x);
        assert!(ReadersLock::share(dir.path()).unwrap().is_some());
    }
}
