//! Give the free pages of `store.db` back to the disk (store.md §5.14).
//!
//! Turso's in-place `VACUUM` does not work with multi-process WAL, so the
//! store is copied (copy.rs), while readers and writers carry on, and the
//! copy then changes places with `store.db`. That exchange happens only when
//! nothing was committed since the copy was started (`Store::commits`), no
//! reader of this handle is out (`ReaderGate`) and no read-only handle has
//! the store open (`ReadersLock`). Otherwise the copy is thrown away: after a
//! commit the pass makes another one, else a later pass does.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use strata_apfs::{IoSide, RenameMode, retry_eintr};
use strata_types::{Code, RepoPath, StrataError};

use crate::errors::{self, NOT_WRITTEN, err, poisoned, sql};
use crate::gate::{POLL, ReadersLock};
use crate::open::{
    check_identity, check_schema, create_private, full_sync_path, hex32, open_conn, pin_writer,
    quick_check_on, remove_sidecars, seal_private,
};
use crate::schema::LATEST;
use crate::seams::Seam;
use crate::sql::{self, Connection};
use crate::{Result, Stop, Store, copy};

const OP: &str = "compact";
/// Copies made before giving up because writes kept landing meanwhile.
const ATTEMPTS: u32 = 3;
/// How long to wait for readers to finish: for read-only handles, before the
/// copy and again before the exchange, and then for readers of this handle.
const READERS_WAIT: Duration = Duration::from_millis(500);
/// How long the exchange waits for a write that is under way, and with it
/// every command that opens the store to read.
const WRITER_WAIT: Duration = Duration::from_millis(500);
const COPY_BUSY: Duration = Duration::from_secs(2);
/// Free disk space a compaction leaves alone.
const SPACE_RESERVE: u64 = 512 << 20;
const PREFIX: &str = "compact-";

fn sqle(e: sql::Error) -> StrataError {
    sql(e, OP, NOT_WRITTEN)
}

/// `store/tmp/compact-<random>.db`; removed with its sidecars on drop, but
/// not by a panic: after the swap it is the old store.
struct TempDb {
    path: PathBuf,
    /// Below the root, for the rooted rename.
    rel: RepoPath,
    keep: bool,
}

impl TempDb {
    fn new(store: &Store) -> TempDb {
        let rel = format!("store/tmp/{PREFIX}{}.db", hex32());
        TempDb {
            path: store.real_root.join(&rel),
            rel: RepoPath::try_from(rel).expect("internal store path"),
            keep: false,
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        if !self.keep && !thread::panicking() {
            let _ = fs::remove_file(&self.path);
            let _ = remove_sidecars(&self.path, OP);
        }
    }
}

enum Exchange {
    Done,
    /// Something was committed after the copy was started.
    Changed,
    /// Somebody else is reading the store.
    InUse,
}

/// Poisons the handle if its thread panics. During the exchange
/// `Store::db` is no connection to the store, and must not become one that
/// later writes use.
struct PoisonOnPanic<'a>(&'a AtomicBool);

impl Drop for PoisonOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

/// Whether the whole WAL went into `db`; a reader can keep it from that.
fn fold_wal(c: &Connection, db: &Path) -> Result<bool> {
    match c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    }) {
        Ok(0) => {}
        Ok(_) | Err(sql::Error::Busy(_)) => return Ok(false),
        Err(e) => return Err(sqle(e)),
    }
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    match retry_eintr(|| fs::metadata(&wal)) {
        Ok(m) => Ok(m.len() == 0),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(errors::io(&e, IoSide::Read, &wal, OP, NOT_WRITTEN)),
    }
}

impl Store {
    /// Rewrite `store.db` without its free pages when they are at least
    /// `min_freelist_ratio` of the file and `min_freelist_bytes`. `false`:
    /// not worth it, not possible right now, or ended by `stop`; the store
    /// is as it was.
    pub fn maybe_compact_hot(
        &self,
        min_freelist_ratio: f64,
        min_freelist_bytes: u64,
        stop: Stop<'_>,
    ) -> Result<bool> {
        self.writable()?;
        let _one = match self.compacting.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(false),
        };
        let store_dir = self.store_dir();
        clear_leftovers(&store_dir.join("tmp"))?;
        let Some(used) = self.bytes_to_keep(min_freelist_ratio, min_freelist_bytes)? else {
            return Ok(false);
        };
        // Pages can end up half empty, so the copy may be twice as large.
        let need = used.saturating_mul(2).saturating_add(SPACE_RESERVE);
        let space = strata_apfs::volume_space(&store_dir)
            .map_err(|e| errors::io(&e, IoSide::Read, &store_dir, OP, NOT_WRITTEN))?;
        // A handle that is open now would refuse the exchange later: look
        // before spending the copy.
        if space.free < need || ReadersLock::exclusive(&store_dir, OP, READERS_WAIT)?.is_none() {
            return Ok(false);
        }
        for _ in 0..ATTEMPTS {
            let seen = self.commits.load(Ordering::SeqCst);
            let outdated = || self.commits.load(Ordering::SeqCst) != seen;
            let mut copy = TempDb::new(self);
            if !self.copy_into(&copy, &|| stop() || outdated())? {
                if stop() {
                    return Ok(false);
                }
                continue;
            }
            self.seams.pause_if(&Seam::CompactPauseAfterCopy);
            match self.exchange(&mut copy, seen)? {
                Exchange::Done => return Ok(true),
                Exchange::Changed => {}
                Exchange::InUse => return Ok(false),
            }
        }
        Ok(false)
    }

    /// The bytes in use, if enough of the file is free pages.
    fn bytes_to_keep(&self, min_ratio: f64, min_bytes: u64) -> Result<Option<u64>> {
        let (pages, free, size) = self.read(|c| {
            let get = |name: &str| -> Result<u64> {
                c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
                    .map_err(sqle)
            };
            Ok((
                get("page_count")?,
                get("freelist_count")?,
                get("page_size")?,
            ))
        })?;
        let enough = free > 0
            && free.saturating_mul(size) >= min_bytes
            && free as f64 >= min_ratio * pages as f64;
        Ok(enough.then(|| pages.saturating_sub(free).saturating_mul(size)))
    }

    /// Write the store's current contents into `copy`, on a connection of
    /// its own: neither readers nor writers wait. `false`: ended by `stop`.
    fn copy_into(&self, copy: &TempDb, stop: Stop<'_>) -> Result<bool> {
        let _pass = self.gate.enter();
        let from = open_conn(&self.db_path()).map_err(sqle)?;
        from.busy_timeout(COPY_BUSY).map_err(sqle)?;
        // One snapshot to copy from and to compare with.
        from.execute_batch("BEGIN DEFERRED").map_err(sqle)?;
        let done = self.write_copy(&from, copy, stop);
        let _ = from.close();
        done
    }

    /// The copy has to open as a store does, with the rows of `from`; it
    /// ends up as one durable file.
    fn write_copy(&self, from: &Connection, copy: &TempDb, stop: Stop<'_>) -> Result<bool> {
        let to = create_private(&copy.path, OP)?;
        if !copy::fill(from, &to, stop)? || !copy::compare(from, &to, stop)? {
            return Ok(false);
        }
        check_identity(&to, OP)?;
        pin_writer(&to, OP)?;
        check_schema(&to, OP, LATEST)?;
        quick_check_on(&to)?;
        seal_private(to, &copy.path, OP)?;
        Ok(true)
    }

    /// Let `copy` and `store.db` change places, with writers (L2) and every
    /// reader held back.
    fn exchange(&self, copy: &mut TempDb, seen: u64) -> Result<Exchange> {
        // Before L2: a command can have the store open while it waits for the
        // daemon to write something.
        let Some(others) = ReadersLock::exclusive(&self.store_dir(), OP, READERS_WAIT)? else {
            return Ok(Exchange::InUse);
        };
        let Some(mut db) = self.writer_within(WRITER_WAIT) else {
            // A long write outdates the copy. Wait for its end, so that it does
            // not outdate the next copy too, and let commands read meanwhile.
            drop(others);
            drop(self.db.lock());
            return Ok(Exchange::Changed);
        };
        let _hold = self.writer.hold(OP);
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(poisoned());
        }
        if self.commits.load(Ordering::SeqCst) != seen {
            return Ok(Exchange::Changed);
        }
        let Some(_ours) = self.gate.close(READERS_WAIT) else {
            return Ok(Exchange::InUse);
        };
        self.seams.pause_if(&Seam::CompactPauseInExchange);
        self.readers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        if !db.is_autocommit() {
            let _ = db.execute_batch("ROLLBACK");
        }
        if !fold_wal(&db, &self.db_path())? {
            return Ok(Exchange::InUse);
        }
        full_sync_path(&self.db_path(), OP, NOT_WRITTEN)?;
        // Turso opens a file once per process, so the new file can only be
        // opened when no connection to the old one is left.
        let idle = sql::open_in_memory().map_err(sqle)?;
        let _panics = PoisonOnPanic(&self.poisoned);
        let _ = std::mem::replace(&mut *db, idle).close();
        self.abort_after(1);
        let mut swapped = false;
        match self.swap_and_open(copy, &mut swapped) {
            Ok(c) => {
                *db = c;
                Ok(Exchange::Done)
            }
            Err(e) => Err(self.put_back(&mut db, copy, swapped, e)),
        }
    }

    /// L2, unless a write holds it for all of `wait`.
    fn writer_within(&self, wait: Duration) -> Option<MutexGuard<'_, Connection>> {
        let deadline = Instant::now() + wait;
        loop {
            match self.db.try_lock() {
                Ok(db) => return Some(db),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
                Err(TryLockError::WouldBlock) => thread::sleep(POLL),
            }
        }
    }

    fn swap_and_open(&self, copy: &TempDb, swapped: &mut bool) -> Result<Connection> {
        // The old file's WAL must never be replayed over the new file, so
        // its removal reaches the disk before the exchange does.
        remove_sidecars(&self.db_path(), OP)?;
        self.sync_dirs()?;
        self.abort_after(2);
        self.swap(copy)?;
        *swapped = true;
        self.abort_after(3);
        self.sync_dirs()?;
        self.abort_after(4);
        self.reopen()
    }

    /// The exchange failed. The old file is whole (its WAL was folded in),
    /// so it goes back and is opened again. Only when that fails too is the
    /// handle poisoned, with both files left where they are.
    fn put_back(
        &self,
        db: &mut Connection,
        copy: &mut TempDb,
        swapped: bool,
        cause: StrataError,
    ) -> StrataError {
        let back = || -> Result<Connection> {
            if swapped {
                remove_sidecars(&self.db_path(), OP)?;
                self.swap(copy)?;
                self.sync_dirs()?;
            }
            self.reopen()
        };
        match back() {
            Ok(c) => {
                *db = c;
                cause
            }
            Err(e) => {
                copy.keep = true;
                self.poisoned.store(true, Ordering::SeqCst);
                errors::with(cause, "put_back", e.message)
            }
        }
    }

    fn swap(&self, copy: &TempDb) -> Result<()> {
        let live = RepoPath::try_from("store/store.db".to_string()).expect("internal store path");
        strata_apfs::rename_rooted(&self.real_root, &copy.rel, &live, RenameMode::Swap)
            .map_err(|e| errors::annotate(e, OP, NOT_WRITTEN))
    }

    fn sync_dirs(&self) -> Result<()> {
        let store_dir = self.store_dir();
        self.sync_dir(&store_dir)?;
        self.sync_dir(&store_dir.join("tmp"))
    }

    fn sync_dir(&self, dir: &Path) -> Result<()> {
        full_sync_path(dir, OP, NOT_WRITTEN)?;
        self.seams.dir_barriers.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Opening creates a new WAL file. Its entry has to be on disk before the
    /// first commit goes into it.
    fn reopen(&self) -> Result<Connection> {
        let c = open_conn(&self.db_path()).map_err(sqle)?;
        check_identity(&c, OP)?;
        pin_writer(&c, OP)?;
        self.sync_dir(&self.store_dir())?;
        if self.seams.hit(&Seam::CompactPanics) {
            panic!("test seam");
        }
        if self.seams.hit(&Seam::CompactReopenFails) {
            return Err(err(
                Code::Unknown,
                "opening the store after the exchange failed (test seam)",
                json!({ "op": OP, "outcome": NOT_WRITTEN }),
            ));
        }
        Ok(c)
    }

    fn abort_after(&self, step: u32) {
        if self.seams.hit(&Seam::CompactAbortAfter { n: step }) {
            std::process::abort();
        }
    }
}

/// Remove what an interrupted compaction left in `store/tmp`. After a crash
/// in the exchange that is either an unused copy or the old store, whose
/// place the copy has already taken.
fn clear_leftovers(tmp: &Path) -> Result<()> {
    let fail = |e: io::Error| errors::io(&e, IoSide::Write, tmp, OP, NOT_WRITTEN);
    fs::create_dir_all(tmp).map_err(fail)?;
    for entry in fs::read_dir(tmp).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        if entry.file_name().to_string_lossy().starts_with(PREFIX) {
            fs::remove_file(entry.path()).map_err(fail)?;
        }
    }
    Ok(())
}
