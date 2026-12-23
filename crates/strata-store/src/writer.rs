//! Who holds the store's one writer connection (L2), since when, and how many
//! writes wait for it (store.md §5.15).
//!
//! Reading this takes no lock. Whoever asks must not end up in the queue it
//! asks about, and a write pays a few atomic stores for being visible.

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::Store;

/// Words of eight bytes kept of an operation's name.
const OP_WORDS: usize = 4;

/// What [`Store::writer_status`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriterStatus {
    /// `None`: nothing is written right now.
    pub hold: Option<WriterHold>,
    /// Writes waiting for their turn.
    pub waiting: u64,
}

/// One write, from the moment it has the writer to itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriterHold {
    /// Tells this hold from every other one of the same `Store`.
    pub id: u64,
    /// The store operation, such as `gc_repo` or `record_checkpoint`.
    pub op: String,
    pub since: SystemTime,
    pub held: Duration,
}

pub(crate) struct Writer {
    /// `Store::write` counts itself in, and out again once it has L2.
    pub(crate) waiting: AtomicU64,
    /// Id of the current hold; 0 when there is none. The fields below change
    /// only while this is 0, so what was read of them belongs to one hold if
    /// this had the same value before and after.
    current: AtomicU64,
    last_id: AtomicU64,
    op: [AtomicU64; OP_WORDS],
    /// Since the Unix epoch.
    since_ns: AtomicU64,
    /// Since `opened`.
    start_ns: AtomicU64,
    opened: Instant,
}

impl Default for Writer {
    fn default() -> Writer {
        Writer {
            waiting: AtomicU64::new(0),
            current: AtomicU64::new(0),
            last_id: AtomicU64::new(0),
            op: Default::default(),
            since_ns: AtomicU64::new(0),
            start_ns: AtomicU64::new(0),
            opened: Instant::now(),
        }
    }
}

/// The current hold until dropped.
pub(crate) struct Hold<'a>(&'a AtomicU64);

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.0.store(0, SeqCst);
    }
}

impl Writer {
    /// For the thread that has L2, which it must keep until the guard is
    /// dropped: only one thread at a time may write these fields.
    pub(crate) fn hold(&self, op: &str) -> Hold<'_> {
        for (word, value) in self.op.iter().zip(pack(op)) {
            word.store(value, SeqCst);
        }
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        self.since_ns
            .store(since.map_or(0, |d| d.as_nanos() as u64), SeqCst);
        self.start_ns
            .store(self.opened.elapsed().as_nanos() as u64, SeqCst);
        let id = self.last_id.fetch_add(1, SeqCst) + 1;
        self.current.store(id, SeqCst);
        Hold(&self.current)
    }

    fn status(&self) -> WriterStatus {
        WriterStatus {
            hold: self.current_hold(),
            waiting: self.waiting.load(SeqCst),
        }
    }

    fn current_hold(&self) -> Option<WriterHold> {
        loop {
            let id = self.current.load(SeqCst);
            if id == 0 {
                return None;
            }
            let start = Duration::from_nanos(self.start_ns.load(SeqCst));
            let hold = WriterHold {
                id,
                op: unpack(self.op.each_ref().map(|word| word.load(SeqCst))),
                since: UNIX_EPOCH + Duration::from_nanos(self.since_ns.load(SeqCst)),
                held: self.opened.elapsed().saturating_sub(start),
            };
            // Else the write ended meanwhile: look again.
            if self.current.load(SeqCst) == id {
                return Some(hold);
            }
        }
    }
}

/// `op`, cut to what fits and filled up with zero bytes.
fn pack(op: &str) -> [u64; OP_WORDS] {
    let mut words = [[0; 8]; OP_WORDS];
    for (slot, byte) in words.as_flattened_mut().iter_mut().zip(op.bytes()) {
        *slot = byte;
    }
    words.map(u64::from_le_bytes)
}

fn unpack(words: [u64; OP_WORDS]) -> String {
    let words = words.map(u64::to_le_bytes);
    let bytes = words.as_flattened();
    let end = bytes.iter().position(|byte| *byte == 0);
    String::from_utf8_lossy(&bytes[..end.unwrap_or(bytes.len())]).into_owned()
}

impl Store {
    /// Who writes now and how many wait. Takes no lock, so it answers during
    /// a write that never ends.
    pub fn writer_status(&self) -> WriterStatus {
        self.writer.status()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use super::*;

    #[test]
    fn a_name_that_is_too_long_is_cut() {
        assert_eq!(unpack(pack("")), "");
        assert_eq!(
            unpack(pack("set_removing_if_unchanged")),
            "set_removing_if_unchanged"
        );
        assert_eq!(unpack(pack(&"x".repeat(40))), "x".repeat(32));
    }

    /// Holds come and go while others look: nobody sees the name of one hold
    /// with the id or the time of another.
    #[test]
    fn a_reader_never_mixes_two_holds() {
        const OPS: [&str; 2] = ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "bb"];
        let w = Writer::default();
        let done = AtomicBool::new(false);
        let seen = thread::scope(|s| {
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        let mut seen = 0;
                        while !done.load(SeqCst) {
                            let Some(hold) = w.status().hold else {
                                continue;
                            };
                            assert_eq!(hold.op, OPS[hold.id as usize % 2]);
                            seen += 1;
                        }
                        seen
                    })
                })
                .collect();
            for _ in 0..100_000 {
                let next = OPS[(w.last_id.load(SeqCst) + 1) as usize % 2];
                drop(w.hold(next));
            }
            // A reader that never got a turn above gets one now.
            let last = OPS[(w.last_id.load(SeqCst) + 1) as usize % 2];
            let hold = w.hold(last);
            thread::sleep(Duration::from_millis(50));
            done.store(true, SeqCst);
            let seen: Vec<u64> = readers.into_iter().map(|r| r.join().unwrap()).collect();
            drop(hold);
            seen
        });
        assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
        assert_eq!(
            w.status(),
            WriterStatus {
                hold: None,
                waiting: 0
            }
        );
    }
}
