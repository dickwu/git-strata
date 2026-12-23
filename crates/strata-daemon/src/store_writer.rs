//! Who writes to the store: `daemon_status.store_writer` (FEATURES
//! `daemon_status.store_writer`), and a line on stderr about a write that keeps
//! every other one waiting for long. The store has a single writer, so one slow
//! operation, a gc for example, stops every command that has to record
//! something, `publish` included.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, Thread};
use std::time::Duration;

use serde_json::{Value, json};
use strata_store::{Store, WriterHold, WriterStatus};
use strata_types::serde_rfc3339;

use crate::startup::Core;

/// Ordinary writes take milliseconds.
const SLOW: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(200);

/// The hold's fields are null while nothing is written.
pub(crate) fn status(core: &Core) -> Value {
    let WriterStatus { hold, waiting } = core.store.writer_status();
    let hold = hold.as_ref();
    json!({
        "op": hold.map(|h| &h.op),
        "since": hold.and_then(|h| serde_rfc3339::format(&h.since).ok()),
        "elapsed_ms": hold.map(|h| h.held.as_millis() as u64),
        "waiting": waiting,
    })
}

/// The slow write that was reported last, until it has ended.
#[derive(Default)]
struct Watch(Option<Slow>);

struct Slow {
    hold: WriterHold,
    /// The most writes seen waiting for it.
    waiting: u64,
}

impl Watch {
    /// What there is to say about the writer as it is `now`: a write has
    /// become slow, or the slow one is over.
    fn look(&mut self, now: WriterStatus) -> Vec<String> {
        let WriterStatus { hold, waiting } = now;
        let slow = hold.filter(|h| h.held >= SLOW);
        if let (Some(old), Some(hold)) = (&mut self.0, &slow)
            && old.hold.id == hold.id
        {
            old.hold.held = hold.held;
            old.waiting = old.waiting.max(waiting);
            return Vec::new();
        }
        let ended = self.0.take().map(|old| {
            format!(
                "store writer: {} ended after about {} s; up to {} writes waited",
                old.hold.op,
                old.hold.held.as_secs(),
                old.waiting
            )
        });
        let began = slow.map(|hold| {
            let line = format!(
                "store writer: {} has been writing for {} s; {waiting} writes wait",
                hold.op,
                hold.held.as_secs()
            );
            self.0 = Some(Slow { hold, waiting });
            line
        });
        ended.into_iter().chain(began).collect()
    }
}

/// Lets the watcher look once more and end, also when what it watches panics.
struct Over<'a>(&'a AtomicBool, Thread);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        self.1.unpark();
    }
}

/// Run `f`, and meanwhile report every slow write to `log`. Around all the
/// daemon does with the store, because a write can be slow while it starts, and
/// a stop waits for the one in progress.
pub(crate) fn watched<T>(store: &Store, log: &(dyn Fn(&str) + Sync), f: impl FnOnce() -> T) -> T {
    let over = AtomicBool::new(false);
    thread::scope(|s| {
        let watcher = s.spawn(|| {
            let mut watch = Watch::default();
            loop {
                let last = over.load(Ordering::SeqCst);
                for line in watch.look(store.writer_status()) {
                    log(&line);
                }
                if last {
                    return;
                }
                thread::park_timeout(POLL);
            }
        });
        let _over = Over(&over, watcher.thread().clone());
        f()
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;
    use std::time::{Instant, SystemTime};

    use strata_store::Seam;
    use strata_types::RepoName;

    use super::*;

    fn at(id: u64, held_secs: u64, waiting: u64) -> WriterStatus {
        WriterStatus {
            hold: Some(WriterHold {
                id,
                op: "gc_repo".into(),
                since: SystemTime::now(),
                held: Duration::from_secs(held_secs),
            }),
            waiting,
        }
    }

    #[test]
    fn a_slow_write_is_reported_when_it_becomes_slow_and_when_it_ends() {
        let idle = || WriterStatus {
            hold: None,
            waiting: 0,
        };
        let mut watch = Watch::default();
        assert!(watch.look(idle()).is_empty());
        assert!(watch.look(at(1, 4, 9)).is_empty());
        let began = watch.look(at(1, 5, 2));
        assert_eq!(
            began,
            ["store writer: gc_repo has been writing for 5 s; 2 writes wait"]
        );
        // Once per write, however long it takes.
        assert!(watch.look(at(1, 60, 36)).is_empty());
        assert!(watch.look(at(1, 61, 3)).is_empty());
        let ended = watch.look(idle());
        assert_eq!(
            ended,
            ["store writer: gc_repo ended after about 61 s; up to 36 writes waited"]
        );
        assert!(watch.look(idle()).is_empty());
    }

    #[test]
    fn a_slow_write_that_follows_another_is_reported_too() {
        let mut watch = Watch::default();
        assert_eq!(watch.look(at(1, 5, 0)).len(), 1);
        // Another write took over between two looks and is young.
        assert_eq!(watch.look(at(2, 0, 0)).len(), 1);
        assert_eq!(watch.look(at(2, 5, 0)).len(), 1);
        // Both changes at once: the end of one and the start of the next.
        assert_eq!(watch.look(at(3, 6, 0)).len(), 2);
    }

    /// The write ends right before `watched` does.
    #[test]
    fn a_slow_write_has_both_lines_by_the_time_the_watch_is_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap().join("strata");
        let store = Store::open(&root, &[]).unwrap();
        let lines = Mutex::new(Vec::new());
        let log = |line: &str| lines.lock().unwrap().push(line.to_owned());
        let write = || {
            let repo = RepoName::try_from("tool".to_owned()).unwrap();
            let now = SystemTime::now();
            store.record_fetch(&repo, true, None, now).unwrap();
        };
        store.arm(Seam::PauseBeforeCommit);
        watched(&store, &log, || {
            thread::scope(|s| {
                s.spawn(write);
                store.wait_paused();
                let give_up = Instant::now() + Duration::from_secs(60);
                while lines.lock().unwrap().is_empty() && Instant::now() < give_up {
                    thread::sleep(Duration::from_millis(20));
                }
                store.release();
            });
        });
        let lines = lines.into_inner().unwrap();
        let [began, ended] = &lines[..] else {
            panic!("{lines:?}");
        };
        let line = "store writer: record_fetch has been writing for ";
        assert!(began.starts_with(line), "{began}");
        let line = "store writer: record_fetch ended after about ";
        assert!(ended.starts_with(line), "{ended}");
        store.close().unwrap();
    }
}
