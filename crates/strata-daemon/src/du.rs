//! `du` (daemon.md §5.12): cached, CoW-aware disk usage of the strata root.
//!
//! The root is cut into units, each sized by [`strata_apfs::usage_with`]
//! (logical, allocated and private bytes) on a background pass and kept in
//! `<root>/daemon/du/cache.json` (the store schema is pinned, so the cache
//! and the session records live beside it, not in it):
//!
//! | unit | kind |
//! |---|---|
//! | `store/store.db*`, `store/LOCK` | live: sized on every call (a few files) |
//! | `store/blobs/<shard>`, `bases/<repo>/<tree>`, `deps/<repo>/<set>` | immutable: valid while the unit root's inode and mtime are unchanged, for at most a week ([`IMMUTABLE_TTL`]; only `private` can drift) |
//! | `store/tmp`, `bases|deps/<repo>/.<name>`, `sessions/<sid>`, `sessions/.repos/<sid>`, `sessions/.strata-compare` | mutable: also stale after ten minutes |
//! | `store/trash/<entry>`, `store/trash-purge/<entry>` | trash: valid as long as the entry is there, and sized only when a refresh asks for it |
//!
//! `report` lists the units (one readdir per directory level, one lstat per
//! unit, two for trash without figures), answers from the cache with an as-of
//! time per figure and queues every missing or stale unit for the background
//! pass; `refresh` queues all of them. One pass at a time, [`WORKERS`] threads
//! at the default I/O and QoS priority ([`worker_io`]), cancelled when the
//! daemon stops.
//!
//! Trash is large and nobody reads it any more, so a plain read walks none of
//! it but what a refresh failed to measure. `rm` and gc put a directory there
//! with one rename, and its figures move with it if they were still right
//! ([`Du::carry`]). An entry without figures counts as `unmeasured`, never as
//! `pending`.
//!
//! Session savings: what full copies would occupy (logical) minus what the
//! session owns alone (private). `sessions.jsonl` gets one line per session
//! the first time it is sized (`new` for sessions created by this daemon,
//! `seen` for older ones) and one at `rm` (the last cached figures), so the
//! cumulative figure covers every session since the first line; sessions
//! removed before that are unknown. A `new` record also carries
//! `create_ms`, the wall time of the `new` handler that made the session
//! (absent on records written before this field, and on `seen`).
//!
//! Scan progress has two readers. `report` (`scan` in the `du` reply) locks
//! the scan state; `daemon_status.scan` reads [`Du::counts`], copies of the
//! counters stored each time the scan state is unlocked after a change, so
//! it never waits for `scan` or `cache` (a worker holds `cache` under
//! `scan`, and `report` holds `cache` across its lstats).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_apfs::{Usage, usage_of, usage_with};

/// Mutable units are re-sized after this.
pub const MUTABLE_TTL: Duration = Duration::from_secs(600);
/// Immutable units (bases, deps, blobs) are re-sized after this even
/// when their root looks unchanged. Their logical size, allocated size and
/// file count cannot change without the root's inode or mtime changing, so
/// only `private` drifts (when clones elsewhere are removed or written):
/// 0.3.8 refreshes it lazily, weekly (peilin 2026-12-07; it was a day, and a
/// sweep of a few thousand units took longer than that, so the scan never
/// ended).
pub const IMMUTABLE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// Scan threads of one pass. 0.3.8: three, at the default I/O priority (a
/// utility-priority walk of a cold tree was measured at least 7-12 times
/// slower than a default one while the volume was busy; peilin 2026-12-07).
pub const WORKERS: usize = 3;
/// How long a hold waits for a running scan of its session to stop
/// (status-perf D8); past it the caller gets `Busy du_cancel_timeout`.
pub const HOLD_WAIT: Duration = Duration::from_secs(5);
/// store's gc age floor for trash entries (store.md §5.11).
pub const TRASH_FLOOR: Duration = Duration::from_secs(3600);
const SAVE_EVERY: Duration = Duration::from_secs(3);
const CACHE_VERSION: u32 = 1;
const MAX_FAILED: usize = 20;
/// Codex l2r2 #10: an ordinary read queues a unit whose last measurement
/// failed again only this long after the failure (a refresh always does),
/// so a unit that always fails cannot keep a pass running on every poll.
pub const FAILED_RETRY: Duration = MUTABLE_TTL;
/// Codex l3r1 #7: after a full sweep ends, ordinary reads queue no stale
/// unit for this long (new, never-measured units still go), so `running`
/// reads false for a client polling for it (the 0.3.6 contract) even when
/// slow units are past their TTL again by the sweep's end.
pub const SWEEP_IDLE: Duration = Duration::from_secs(120);

/// The command that empties eligible trash (never run by `du`).
pub const GC_COMMAND: &str = "git-strata gc";

fn now_ms() -> u64 {
    since_epoch_ms(SystemTime::now())
}

fn since_epoch_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ts(ms: u64) -> Value {
    strata_types::serde_rfc3339::format(&(UNIX_EPOCH + Duration::from_millis(ms)))
        .map(Value::String)
        .unwrap_or(Value::Null)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The sizes of one unit or a sum of units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Figures {
    pub logical: u64,
    pub allocated: u64,
    pub private: u64,
    pub files: u64,
    pub errors: u64,
    /// Every file reported a private size (APFS).
    pub exact: bool,
}

impl Figures {
    fn zero() -> Figures {
        Figures {
            exact: true,
            ..Figures::default()
        }
    }
    fn add(&mut self, o: &Figures) {
        self.logical += o.logical;
        self.allocated += o.allocated;
        self.private += o.private;
        self.files += o.files;
        self.errors += o.errors;
        self.exact &= o.exact;
    }
}

impl From<Usage> for Figures {
    fn from(u: Usage) -> Figures {
        Figures {
            logical: u.logical,
            allocated: u.allocated,
            private: u.private,
            files: u.files,
            errors: u.errors,
            exact: u.private_exact,
        }
    }
}

/// One cached unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(flatten)]
    pub fig: Figures,
    /// Inode and mtime of the unit root when its scan started.
    pub ino: u64,
    pub mtime_ns: i64,
    /// When its scan ended (ms since the epoch), after `took_ms`.
    pub as_of_ms: u64,
    pub took_ms: u64,
    /// Inode and mtime of the only directory in a base tree's unit: the
    /// figures are that directory's as well. gc retires base generations one
    /// level below the unit (`bases/<repo>/<tree>/<deps>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_child: Option<(u64, i64)>,
}

impl Entry {
    /// The directories these are the figures of, each as an entry of its own.
    fn measured(self) -> impl Iterator<Item = Entry> {
        let child = self.only_child.map(|(ino, mtime_ns)| Entry {
            ino,
            mtime_ns,
            only_child: None,
            ..self
        });
        std::iter::once(self).chain(child)
    }
}

/// A directory in the trash that has no figures.
struct Retired {
    key: String,
    mtime_ns: i64,
    born_ms: u64,
    retired_ms: u64,
}

impl Retired {
    /// Whether `e`, the directory's figures from when it was a unit of `kind`,
    /// were still right when it was retired.
    fn keeps(&self, e: &Entry, kind: Kind) -> bool {
        let mutable = kind == Kind::Mutable;
        // Every publish and every move makes names in a session's root, so its
        // mtime tells nothing about the figures.
        let mtime_ns = if mutable { e.mtime_ns } else { self.mtime_ns };
        if status(Some(e), kind, e.ino, mtime_ns, self.retired_ms) != Status::Fresh {
            return false;
        }
        // Sized right after `new` and never again, a session would pass for
        // almost empty: it needs figures from the second half of its life.
        let measured = e.as_of_ms.saturating_sub(e.took_ms);
        let missed = self.retired_ms.saturating_sub(measured);
        !mutable || missed <= measured.saturating_sub(self.born_ms)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullPass {
    pub started_ms: u64,
    pub ended_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheFile {
    pub version: u32,
    pub units: BTreeMap<String, Entry>,
    #[serde(default)]
    pub last_full: Option<FullPass>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Always,
    Immutable,
    Mutable,
    Trash,
}

impl Kind {
    /// The kind of the unit `key` under the data root, whether or not the
    /// unit still exists.
    fn of(key: &str) -> Kind {
        let parts: Vec<&str> = key.split('/').collect();
        match parts[..] {
            ["store", "trash" | "trash-purge", _] => Kind::Trash,
            ["store", "blobs", _] => Kind::Immutable,
            ["store", n] if n.starts_with("store.db") || n == "LOCK" || n == "READERS" => {
                Kind::Always
            }
            ["bases" | "deps", _, n] if !n.starts_with('.') => Kind::Immutable,
            _ => Kind::Mutable,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Db,
    Blobs,
    Tmp,
    Trash,
    /// `store/trash-purge/<entry>`: trash gc staged, the purger is deleting.
    Purge,
    StoreOther,
    Base(String),
    Deps(String),
    Session(String),
    /// A configured repo's project checkout (`du.checkouts`), outside the data root.
    Checkout(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub key: String,
    pub kind: Kind,
    pub group: Group,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Fresh,
    Stale,
    Pending,
    /// Trash without figures, measured only when a refresh asks for it.
    Unmeasured,
}

/// Cache invalidation (§5.12): a unit's entry is fresh while its root has
/// the same inode and mtime and the entry is younger than its kind's TTL.
/// Trash stays fresh: nothing changes an entry but the purger, which deletes it.
pub fn status(e: Option<&Entry>, kind: Kind, ino: u64, mtime_ns: i64, now_ms: u64) -> Status {
    let Some(e) = e else {
        return match kind {
            Kind::Trash => Status::Unmeasured,
            _ => Status::Pending,
        };
    };
    let ttl = match kind {
        Kind::Always => return Status::Stale,
        Kind::Trash => return Status::Fresh,
        Kind::Immutable => IMMUTABLE_TTL,
        Kind::Mutable => MUTABLE_TTL,
    };
    if e.ino != ino
        || e.mtime_ns != mtime_ns
        || now_ms.saturating_sub(e.as_of_ms) > ttl.as_millis() as u64
    {
        Status::Stale
    } else {
        Status::Fresh
    }
}

/// The units of a [`list_units`] call, and the directories it could not read.
#[derive(Debug, Default)]
pub struct Listing {
    pub units: Vec<Unit>,
    /// Key prefixes (`sessions/`, `bases/app/` …) of directories that exist
    /// but could not be listed: a unit under one is unknown, not gone.
    pub unlisted: Vec<String>,
}

impl Listing {
    /// Whether `key` may still exist although this listing lacks it.
    fn unknown(&self, key: &str) -> bool {
        self.unlisted.iter().any(|p| key.starts_with(p.as_str()))
    }
}

/// The sorted names in `root/rel`. A missing directory has none; one that
/// cannot be read (`EACCES`, `EIO` …, also part way through) has none either
/// and goes to `unlisted` as `rel/` (status-bar §11.4: only a confirmed
/// disappearance drops a unit).
fn names(root: &Path, rel: &str, unlisted: &mut Vec<String>) -> Vec<String> {
    let read = fs::read_dir(root.join(rel)).and_then(|d| {
        d.map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
    });
    match read {
        Ok(v) => {
            let mut v: Vec<String> = v.into_iter().filter_map(|n| n.into_string().ok()).collect();
            v.sort();
            v
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => {
            unlisted.push(format!("{rel}/"));
            Vec::new()
        }
    }
}

/// Every unit under `root` (§5.12 table). Cheap: readdir of the top levels.
/// `store` comes last, and in it the trash before the purge queue: a directory
/// moves in that direction only, so one that is renamed during the listing is
/// in it under one of its names at least.
pub fn list_units(root: &Path) -> Listing {
    let mut out = Vec::new();
    let mut unlisted = Vec::new();
    let mut push = |key: String, group: Group| {
        out.push(Unit {
            kind: Kind::of(&key),
            key,
            group,
        })
    };
    for (top, base) in [("bases", true), ("deps", false)] {
        for repo in names(root, top, &mut unlisted) {
            for n in names(root, &format!("{top}/{repo}"), &mut unlisted) {
                let group = if base {
                    Group::Base(repo.clone())
                } else {
                    Group::Deps(repo.clone())
                };
                push(format!("{top}/{repo}/{n}"), group);
            }
        }
    }
    for n in names(root, "sessions", &mut unlisted) {
        if n == ".repos" {
            for s in names(root, "sessions/.repos", &mut unlisted) {
                push(format!("sessions/.repos/{s}"), Group::Session(s.clone()));
            }
        } else {
            let key = format!("sessions/{n}");
            let group = if key == strata_publish::BENCH_DIR {
                Group::Tmp
            } else {
                Group::Session(n)
            };
            push(key, group);
        }
    }
    for n in names(root, "store", &mut unlisted) {
        match n.as_str() {
            "blobs" => {
                for s in names(root, "store/blobs", &mut unlisted) {
                    push(format!("store/blobs/{s}"), Group::Blobs);
                }
            }
            "trash" => {
                for s in names(root, "store/trash", &mut unlisted) {
                    push(format!("store/trash/{s}"), Group::Trash);
                }
            }
            // next-gc: entries gc queued for the background purger. Shrinking,
            // so a cached size is an upper bound until the entry is gone.
            "trash-purge" => {
                for s in names(root, "store/trash-purge", &mut unlisted) {
                    push(format!("store/trash-purge/{s}"), Group::Purge);
                }
            }
            "tmp" => push("store/tmp".into(), Group::Tmp),
            n if n.starts_with("store.db") || n == "LOCK" || n == "READERS" => {
                push(format!("store/{n}"), Group::Db)
            }
            n => push(format!("store/{n}"), Group::StoreOther),
        }
    }
    Listing {
        units: out,
        unlisted,
    }
}

/// Inode and mtime (ns) of `p`, not following a symlink.
fn stat(p: &Path) -> std::io::Result<(u64, i64)> {
    Ok(identity(&fs::symlink_metadata(p)?))
}

fn identity(m: &fs::Metadata) -> (u64, i64) {
    let ns = m.mtime().saturating_mul(1_000_000_000);
    (m.ino(), ns.saturating_add(m.mtime_nsec()))
}

/// Inode and mtime of the only directory in the base tree unit `key` at `path`,
/// if the unit is still as it was when its scan started (`then`).
fn only_child(key: &str, path: &Path, then: (u64, i64)) -> Option<(u64, i64)> {
    if !key.starts_with("bases/") {
        return None;
    }
    let mut entries = fs::read_dir(path).ok()?;
    let child = entries.next()?.ok()?.path();
    let alone = entries.next().is_none() && stat(path).ok()? == then;
    if alone { stat(&child).ok() } else { None }
}

/// Trash entry names start with the retire time in ms (`<ms>-<hex32>`).
fn trash_age_ms(root: &Path, key: &str, now: u64) -> u64 {
    let name = key.rsplit('/').next().unwrap_or("");
    if let Some(ms) = name
        .split_once('-')
        .and_then(|(ms, _)| ms.parse::<u64>().ok())
    {
        return now.saturating_sub(ms);
    }
    match fs::symlink_metadata(root.join(key)) {
        Ok(m) => {
            let t = (m.mtime().max(m.ctime()).max(0) as u64) * 1000;
            now.saturating_sub(t)
        }
        Err(_) => 0,
    }
}

/// A sum of units with its freshness.
#[derive(Clone, Debug)]
struct Agg {
    fig: Figures,
    units: u64,
    stale: u64,
    pending: u64,
    unmeasured: u64,
    oldest: Option<u64>,
}

impl Default for Agg {
    fn default() -> Agg {
        Agg {
            fig: Figures::zero(),
            units: 0,
            stale: 0,
            pending: 0,
            unmeasured: 0,
            oldest: None,
        }
    }
}

impl Agg {
    fn add(&mut self, e: Option<&Entry>, s: Status) {
        self.units += 1;
        match s {
            Status::Pending => self.pending += 1,
            Status::Stale => self.stale += 1,
            Status::Unmeasured => self.unmeasured += 1,
            Status::Fresh => {}
        }
        if let Some(e) = e {
            self.fig.add(&e.fig);
            self.oldest = Some(self.oldest.map_or(e.as_of_ms, |o| o.min(e.as_of_ms)));
        }
    }
    fn merge(&mut self, o: &Agg) {
        self.fig.add(&o.fig);
        self.units += o.units;
        self.stale += o.stale;
        self.pending += o.pending;
        self.unmeasured += o.unmeasured;
        self.oldest = match (self.oldest, o.oldest) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    fn json(&self) -> Value {
        let f = &self.fig;
        json!({
            "logical": f.logical,
            "allocated": f.allocated,
            "private": f.private,
            "shared": f.allocated.saturating_sub(f.private),
            "files": f.files,
            "exact": f.exact,
            "errors": f.errors,
            "units": self.units,
            "stale": self.stale,
            "pending": self.pending,
            // Left out of the figures until someone asks for a refresh.
            // `complete` ignores them: no scan is on its way for a client to
            // wait for.
            "unmeasured": self.unmeasured,
            "complete": self.pending == 0,
            "as_of": self.oldest.map(ts).unwrap_or(Value::Null),
        })
    }
}

#[derive(Debug, Default)]
struct ScanState {
    /// A pass thread runs (internal: `kick`, `resume_if_queued` and
    /// `wait_idle` key on it). The public `running` is [`ScanState::owed`]
    /// or this.
    running: bool,
    /// A pass thread is sizing the keys it was started with and takes no
    /// more from a read: the pass ends after one sweep, and the next read
    /// after it starts a new pass. Without this, reads every minute kept a
    /// sweep longer than [`MUTABLE_TTL`] from ever ending, so its age (and a
    /// restart's wait on it) grew without bound.
    pass_closed: bool,
    /// A full refresh (`du{refresh}`) asked for while a pass was closed: the
    /// pass runs one more sweep over these keys when its own ends, so the
    /// refresh is never lost and `last_full` only covers a sweep that began
    /// after the request.
    follow_up: Option<Vec<String>>,
    /// After a user's cancel (`du{cancel}`), reads queue nothing before this
    /// wall time (ms) unless they ask for a refresh; the cached figures stay.
    quiet_until_ms: Option<u64>,
    /// When a full sweep ended: ordinary reads queue no stale unit before
    /// this time ([`SWEEP_IDLE`], on [`Du::clock_ms`]); a refresh clears it.
    idle_until_ms: Option<u64>,
    /// Bumped (under this lock) only when a full sweep ends, with its
    /// `last_full` (Codex l2r2 #10). `report` holds back a completion
    /// newer than its figures by this counter, so incidental partial
    /// passes (retries of stale units) never hide a finished sweep.
    sweeps: u64,
    started_ms: u64,
    queue: VecDeque<String>,
    queued: HashSet<String>,
    done: u64,
    /// Private bytes (APFS private size, summed per file: blocks only one
    /// file owns, so an extent shared by clones counts nowhere, whether the
    /// other clone is in the same unit or another) and files of the
    /// units measured since the pass started (partial totals for the status
    /// bar; 0.3.8). 0.3.8 summed `allocated`, which counts a shared clone
    /// extent once per file and read 9.1 TB on a volume holding 1.3 TB. The
    /// field name stays for wire compatibility.
    measured_bytes: u64,
    measured_files: u64,
    failed: VecDeque<(String, String)>,
    full_started: Option<u64>,
    /// Sessions created by this daemon whose `new` record is still due,
    /// with the wall time of their `new` when it was measured.
    new_due: HashMap<String, Option<u64>>,
    last_save: Option<Instant>,
    /// Sessions held by a write (status-perf D8): their units are neither
    /// queued nor scanned while held. A count per session.
    holds: HashMap<String, usize>,
    /// The scans running now, each with its own cancel token.
    active: HashMap<String, Arc<AtomicBool>>,
    /// Units whose last scan failed: error and when (ms), one entry per
    /// unit, dropped when the unit is measured or confirmed gone (`ENOENT`,
    /// or absent from a listing that could read its directory). `failed` is
    /// the history of attempts instead.
    unresolved: BTreeMap<String, (String, u64)>,
}

/// The counters `daemon_status.scan` reads ([`Du::counts`]).
#[derive(Debug, Default)]
struct Counts {
    /// Public `running`: a pass runs or a sweep is owed.
    running: AtomicBool,
    /// Public `paused`: no pass runs, but a sweep is owed or units wait.
    paused: AtomicBool,
    started_ms: AtomicU64,
    active: AtomicU64,
    queued: AtomicU64,
    done: AtomicU64,
    measured_bytes: AtomicU64,
    measured_files: AtomicU64,
    full: AtomicBool,
    unresolved: AtomicU64,
}

impl Counts {
    fn copy(&self, st: &ScanState) {
        let n = |len: usize| len as u64;
        self.running.store(st.public_running(), Ordering::Relaxed);
        self.paused.store(st.paused(), Ordering::Relaxed);
        self.started_ms.store(st.started_ms, Ordering::Relaxed);
        self.active.store(n(st.active.len()), Ordering::Relaxed);
        self.queued.store(n(st.queue.len()), Ordering::Relaxed);
        self.done.store(st.done, Ordering::Relaxed);
        self.measured_bytes
            .store(st.measured_bytes, Ordering::Relaxed);
        self.measured_files
            .store(st.measured_files, Ordering::Relaxed);
        self.full.store(st.owed(), Ordering::Relaxed);
        self.unresolved
            .store(n(st.unresolved.len()), Ordering::Relaxed);
    }
}

/// The scan state, locked ([`Du::scan_state`]). Dropping it copies the counters
/// into [`Du::counts`] while the lock is still held, so the copies follow
/// every change made under it, in order.
struct ScanGuard<'a> {
    counts: &'a Counts,
    st: MutexGuard<'a, ScanState>,
}

impl Drop for ScanGuard<'_> {
    fn drop(&mut self) {
        self.counts.copy(&self.st);
    }
}

impl std::ops::Deref for ScanGuard<'_> {
    type Target = ScanState;
    fn deref(&self) -> &ScanState {
        &self.st
    }
}

impl std::ops::DerefMut for ScanGuard<'_> {
    fn deref_mut(&mut self) -> &mut ScanState {
        &mut self.st
    }
}

impl ScanState {
    /// A full sweep is owed: one is under way (`full_started`) or a refresh
    /// waits for its turn (`follow_up`, e.g. behind a drain). Codex r3 #7.
    fn owed(&self) -> bool {
        self.full_started.is_some() || self.follow_up.is_some()
    }

    /// Public `running`: "a sweep is owed or a pass runs". A caller that
    /// asked for a refresh polls until this is false; it stays true through
    /// a drain that holds the sweep back (then `paused` is true).
    fn public_running(&self) -> bool {
        self.running || self.owed()
    }

    /// Public `paused`: no pass runs (a drain stopped it or holds it back),
    /// yet a sweep is owed or units wait in the queue.
    fn paused(&self) -> bool {
        !self.running && (self.owed() || !self.queue.is_empty())
    }

    /// Queue a pending full refresh as a new sweep starting now.
    fn start_follow_up(&mut self) {
        let Some(keys) = self.follow_up.take() else {
            return;
        };
        self.full_started = Some(now_ms());
        self.started_ms = now_ms();
        self.reset_progress();
        for k in keys {
            if !self.held(&k) && self.queued.insert(k.clone()) {
                self.queue.push_back(k);
            }
        }
    }

    /// A new progress interval (a pass or a follow-up sweep starts, or a
    /// refresh is owed): units done and the partial totals count from zero
    /// together (Codex du-speed r1 #1).
    fn reset_progress(&mut self) {
        self.done = 0;
        self.measured_bytes = 0;
        self.measured_files = 0;
    }

    fn held(&self, key: &str) -> bool {
        session_of(key).is_some_and(|sid| self.holds.contains_key(sid))
    }

    fn scanning(&self, sid: &str) -> bool {
        self.active.keys().any(|k| session_of(k) == Some(sid))
    }
}

const CHECKOUT_PREFIX: &str = "checkout/";

/// The unit key of a repo's project checkout.
pub fn checkout_key(repo: &str) -> String {
    format!("{CHECKOUT_PREFIX}{repo}")
}

/// The session a unit key belongs to: the first path component after
/// `sessions/.repos/` or `sessions/`. A name with a dot in front is strata's
/// own directory (`.repos`, the place of a comparison) and no session.
/// The one decoder for keys → sessions (recording, removal, holds).
pub fn session_of(key: &str) -> Option<&str> {
    let rest = key
        .strip_prefix("sessions/.repos/")
        .or_else(|| key.strip_prefix("sessions/"))?;
    let sid = rest.split('/').next().unwrap_or("");
    (!sid.is_empty() && !sid.starts_with('.')).then_some(sid)
}

/// A write's hold on its sessions' du units (status-perf D8); released on
/// drop. Units become queueable again; nothing is queued by the release.
pub struct DuHold {
    du: Arc<Du>,
    sids: Vec<String>,
}

impl Drop for DuHold {
    fn drop(&mut self) {
        let mut st = lock(&self.du.scan);
        for sid in &self.sids {
            if let Some(n) = st.holds.get_mut(sid) {
                *n -= 1;
                if *n == 0 {
                    st.holds.remove(sid);
                }
            }
        }
    }
}

/// The du state of one daemon; shared with its scan thread.
/// Lock order (review P1-4): `recorded` → `scan` → `cache`. A path that
/// needs two of them takes them in that order or one at a time.
pub struct Du {
    drain: crate::drain::Drain,
    root: PathBuf,
    dir: PathBuf,
    cache: Mutex<CacheFile>,
    scan: Mutex<ScanState>,
    /// Copies of `scan`'s counters, read without a lock.
    counts: Counts,
    /// Signalled (with `scan`) when a scan ends.
    scan_done: Condvar,
    recorded: Mutex<Option<HashSet<String>>>,
    /// Repo name -> checkout path, from the current config (`set_checkouts`).
    /// Units `checkout/<repo>` resolve through it, not through `root`.
    checkouts: Mutex<BTreeMap<String, PathBuf>>,
    stop: AtomicBool,
    /// Test only: runs in `report` after the figures are read, before the
    /// scan state is (Codex l2r1 #10).
    #[cfg(test)]
    after_figures: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test only: added to the wall clock this `Du` reads (a walk that
    /// takes minutes without waiting for them, Codex l2r3 #6).
    #[cfg(test)]
    skew_ms: Arc<AtomicU64>,
    /// Test only: the sizing function background passes use.
    #[cfg(test)]
    walk: Mutex<Option<Arc<PassWalk>>>,
}

/// Owns the [`Du`]; stops its scan when dropped (the daemon going away).
pub struct DuHandle(pub Arc<Du>);

impl Drop for DuHandle {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
}

impl std::ops::Deref for DuHandle {
    type Target = Arc<Du>;
    fn deref(&self) -> &Arc<Du> {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub event: String,
    pub session: String,
    pub at_ms: u64,
    #[serde(default)]
    pub fig: Option<Figures>,
    #[serde(default)]
    pub as_of_ms: Option<u64>,
    /// `new` records only: how long the `new` handler took (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_ms: Option<u64>,
}

impl Du {
    /// `root` is the strata root; state goes to `<root>/daemon/du/`.
    pub fn open(root: &Path) -> DuHandle {
        Self::open_guarded(root, Default::default())
    }

    pub(crate) fn open_guarded(root: &Path, drain: crate::drain::Drain) -> DuHandle {
        let dir = root.join("daemon/du");
        let cache = fs::read(dir.join("cache.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<CacheFile>(&b).ok())
            .filter(|c| c.version == CACHE_VERSION)
            .unwrap_or(CacheFile {
                version: CACHE_VERSION,
                ..CacheFile::default()
            });
        DuHandle(Arc::new(Du {
            drain,
            root: root.to_path_buf(),
            dir,
            cache: Mutex::new(cache),
            scan: Mutex::new(ScanState::default()),
            counts: Counts::default(),
            scan_done: Condvar::new(),
            recorded: Mutex::new(None),
            checkouts: Mutex::new(BTreeMap::new()),
            stop: AtomicBool::new(false),
            #[cfg(test)]
            after_figures: Mutex::new(None),
            #[cfg(test)]
            skew_ms: Arc::default(),
            #[cfg(test)]
            walk: Mutex::new(None),
        }))
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// The configured checkouts (`repo -> path`). A repo that left the
    /// config, or whose path changed, loses its cached figures: the next
    /// `du` shows the new one as not measured yet.
    pub fn set_checkouts(&self, repos: BTreeMap<String, PathBuf>) {
        let mut now = lock(&self.checkouts);
        if *now == repos {
            return;
        }
        let stale: Vec<String> = now
            .iter()
            .filter(|(r, p)| repos.get(*r) != Some(*p))
            .map(|(r, _)| checkout_key(r))
            .collect();
        *now = repos;
        drop(now);
        if !stale.is_empty() {
            let mut cache = lock(&self.cache);
            for k in &stale {
                cache.units.remove(k);
            }
        }
    }

    /// Where a unit lives: a checkout through the config, any other unit
    /// under the data root. `None` for a checkout no longer configured.
    fn path_of(&self, key: &str) -> Option<PathBuf> {
        match key.strip_prefix(CHECKOUT_PREFIX) {
            Some(repo) => lock(&self.checkouts).get(repo).cloned(),
            None => Some(self.root.join(key)),
        }
    }

    /// Lock the scan state; the counters are copied when the guard drops.
    fn scan_state(&self) -> ScanGuard<'_> {
        ScanGuard {
            counts: &self.counts,
            st: lock(&self.scan),
        }
    }

    /// `daemon_status.scan`: `{running, paused, active, queued, done, full,
    /// unresolved_n}` from the copied counters (no lock; the fields may be
    /// a moment apart). `running` means a sweep is owed or a pass runs;
    /// `paused` (added in 0.3.7; absent reads as false) that none runs now.
    pub fn counts(&self) -> Value {
        let c = &self.counts;
        json!({
            "running": c.running.load(Ordering::Relaxed),
            "paused": c.paused.load(Ordering::Relaxed),
            "active": c.active.load(Ordering::Relaxed),
            "queued": c.queued.load(Ordering::Relaxed),
            "done": c.done.load(Ordering::Relaxed),
            "measured_bytes": c.measured_bytes.load(Ordering::Relaxed),
            "measured_files": c.measured_files.load(Ordering::Relaxed),
            "full": c.full.load(Ordering::Relaxed),
            "unresolved_n": c.unresolved.load(Ordering::Relaxed),
        })
    }

    /// `daemon_status.progress` row for the scan, from the copied counters:
    /// units done of units known (done + queued + active), and the time
    /// since the pass started. `paused: true` while a drain holds the scan
    /// back. `None` when the scan is neither running nor paused.
    pub fn progress_row(&self) -> Option<Value> {
        let c = &self.counts;
        let paused = c.paused.load(Ordering::Relaxed);
        if !c.running.load(Ordering::Relaxed) && !paused {
            return None;
        }
        let done = c.done.load(Ordering::Relaxed);
        let total = done + c.queued.load(Ordering::Relaxed) + c.active.load(Ordering::Relaxed);
        let started = c.started_ms.load(Ordering::Relaxed);
        Some(json!({
            "id": "du_scan",
            "source": "daemon",
            "kind": "du_scan",
            "done": done,
            "total": total,
            "unit": "units",
            "measured_bytes": c.measured_bytes.load(Ordering::Relaxed),
            "elapsed_ms": now_ms().saturating_sub(started),
            "cancel": "cancel",
            "paused": paused,
        }))
    }

    /// A user's cancel (`du{cancel:true}`): the queue is emptied, running
    /// unit scans are given up (they write nothing, so the cache keeps its
    /// last figures) and the pass ends. Reads queue nothing for
    /// [`MUTABLE_TTL`] unless they ask for a refresh.
    pub fn cancel_scan(&self) -> Value {
        let mut st = self.scan_state();
        let ScanState {
            running,
            queue,
            queued,
            active,
            full_started,
            quiet_until_ms,
            follow_up,
            ..
        } = &mut *st;
        let dropped = queue.len();
        queue.clear();
        *follow_up = None;
        queued.retain(|k| active.contains_key(k));
        *full_started = None;
        for token in active.values() {
            token.store(true, Ordering::SeqCst);
        }
        *quiet_until_ms = Some(now_ms() + MUTABLE_TTL.as_millis() as u64);
        json!({"cancelled": *running, "dropped": dropped})
    }

    pub fn cache_path(&self) -> PathBuf {
        self.dir.join("cache.json")
    }

    pub fn records_path(&self) -> PathBuf {
        self.dir.join("sessions.jsonl")
    }

    /// The `du` reply: cached figures now, missing or stale units queued
    /// (every unit when `refresh`).
    pub fn report(self: &Arc<Self>, refresh: bool) -> Value {
        let t0 = Instant::now();
        // Codex l2r1 #10: the completion state the figures below are at
        // least as new as. `scan_since` reports nothing newer as complete.
        let (sweeps, last_full) = {
            let st = self.scan_state();
            (st.sweeps, lock(&self.cache).last_full)
        };
        let now = self.clock_ms();
        let listing = list_units(&self.root);
        let checkouts = lock(&self.checkouts).clone();
        let mut units = listing.units.clone();
        for repo in checkouts.keys() {
            units.push(Unit {
                key: checkout_key(repo),
                kind: Kind::Mutable,
                group: Group::Checkout(repo.clone()),
            });
        }
        let units = &units;
        let mut due = Vec::new();
        let mut stale_due = HashSet::new();
        let mut groups: BTreeMap<Group, Agg> = BTreeMap::new();
        let (mut eligible, mut young) = (Agg::default(), Agg::default());
        let (mut eligible_n, mut young_n, mut purge_n) = (0u64, 0u64, 0u64);
        let present: HashSet<&str> = units.iter().map(|u| u.key.as_str()).collect();
        // A unit missing from the listing is gone unless it is queued or
        // under a directory that could not be listed (status-bar §11.4).
        let keep = |k: &str, queued: &HashSet<String>| {
            present.contains(k) || queued.contains(k) || listing.unknown(k)
        };
        // Review P1-4: lock order is `recorded` → `scan` → `cache`; the
        // queue is read before the cache lock, never inside it. A unit gone
        // is no longer unresolved.
        let (queued, failed, retry_later, idle) = {
            let mut st = self.scan_state();
            let idle = st.idle_until_ms.is_some_and(|t| now < t);
            let ScanState {
                unresolved, queued, ..
            } = &mut *st;
            unresolved.retain(|k, _| keep(k, queued));
            let failed: HashSet<String> = unresolved.keys().cloned().collect();
            // Codex l2r2 #10: failed recently, retried on a refresh or
            // after FAILED_RETRY, not by every ordinary read.
            let retry_later: HashSet<String> = unresolved
                .iter()
                .filter(|(_, (_, at))| now.saturating_sub(*at) < FAILED_RETRY.as_millis() as u64)
                .map(|(k, _)| k.clone())
                .collect();
            (queued.clone(), failed, retry_later, idle)
        };
        {
            let mut cache = lock(&self.cache);
            let trash = units.iter().filter(|u| u.kind == Kind::Trash);
            self.carry(&mut cache.units, trash.map(|u| u.key.clone()));
            // An `rm` that ended after the listing has put trash in the cache.
            let trashed = |k: &str| Kind::of(k) == Kind::Trash && stat(&self.root.join(k)).is_ok();
            cache.units.retain(|k, _| keep(k, &queued) || trashed(k));
            for u in units {
                let Some(path) = self.path_of(&u.key) else {
                    continue;
                };
                let Ok((ino, mtime)) = stat(&path) else {
                    // A checkout that cannot be read stays listed as not measured.
                    if matches!(u.group, Group::Checkout(_)) {
                        groups
                            .entry(u.group.clone())
                            .or_default()
                            .add(cache.units.get(&u.key), Status::Pending);
                    }
                    continue;
                };
                let (entry, st) = if u.kind == Kind::Always {
                    match usage_of(&path) {
                        Ok(us) => (
                            Some(Entry {
                                fig: us.into(),
                                ino,
                                mtime_ns: mtime,
                                as_of_ms: now,
                                took_ms: 0,
                                only_child: None,
                            }),
                            Status::Fresh,
                        ),
                        Err(_) => (None, Status::Pending),
                    }
                } else {
                    let e = cache.units.get(&u.key).copied();
                    let s = status(e.as_ref(), u.kind, ino, mtime, now);
                    // Codex l3r1 #7: right after a sweep only never-measured
                    // units go; stale ones wait for the idle window's end.
                    let wanted = match s {
                        // A refresh asked for it and could not measure it.
                        Status::Fresh | Status::Unmeasured => !idle && failed.contains(&u.key),
                        Status::Stale => !idle,
                        Status::Pending => true,
                    };
                    if refresh || (wanted && !retry_later.contains(&u.key)) {
                        due.push(u.key.clone());
                        if s == Status::Stale {
                            stale_due.insert(u.key.clone());
                        }
                    }
                    (e, s)
                };
                groups
                    .entry(u.group.clone())
                    .or_default()
                    .add(entry.as_ref(), st);
                if u.group == Group::Purge {
                    purge_n += 1;
                }
                if u.group == Group::Trash {
                    if trash_age_ms(&self.root, &u.key, now) >= TRASH_FLOOR.as_millis() as u64 {
                        eligible.add(entry.as_ref(), st);
                        eligible_n += 1;
                    } else {
                        young.add(entry.as_ref(), st);
                        young_n += 1;
                    }
                }
            }
        }
        // Between the figures and the scan state (Codex l3r1 §3): a sweep
        // ending here is what `scan_since`'s generation check guards.
        #[cfg(test)]
        if let Some(hook) = lock(&self.after_figures).take() {
            hook();
        }
        // Codex l2r3 #6: an ordinary poll reports the scan as it was before
        // this read queued anything, so a sweep that ended is observed as
        // complete before the next partial pass (stale units) starts. A
        // refresh reports after queueing: its sweep is owed from now.
        let observed = (!refresh).then(|| self.scan_since(sweeps, last_full));
        due.sort_by_key(|k| queue_rank(k, stale_due.contains(k)));
        self.enqueue_selected(due, &stale_due, refresh);

        let get = |g: &Group| groups.get(g).cloned().unwrap_or_default();
        let mut store = Agg::default();
        for g in [
            Group::Db,
            Group::Blobs,
            Group::Tmp,
            Group::Trash,
            Group::Purge,
            Group::StoreOther,
        ] {
            let mut sum = get(&g);
            if matches!(g, Group::Trash | Group::Purge) {
                // Months old and still right. `total` would keep that date.
                sum.oldest = None;
            }
            store.merge(&sum);
        }
        let mut total = store.clone();
        let mut bases = serde_json::Map::new();
        let mut deps = serde_json::Map::new();
        let mut sessions = Vec::new();
        let recs = self.records();
        let created = Self::create_times(&recs);
        let mut live = Agg::default();
        let mut bases_all = Agg::default();
        let mut deps_all = Agg::default();
        for (g, a) in &groups {
            match g {
                Group::Base(r) => {
                    bases.insert(r.clone(), a.json());
                    bases_all.merge(a);
                }
                Group::Deps(r) => {
                    deps.insert(r.clone(), a.json());
                    deps_all.merge(a);
                }
                Group::Session(s) => {
                    let mut j = a.json();
                    j["session"] = json!(s);
                    j["savings"] = json!(a.fig.logical.saturating_sub(a.fig.private));
                    j["create_ms"] = created.get(s.as_str()).map_or(Value::Null, |&ms| json!(ms));
                    sessions.push(j);
                    live.merge(a);
                }
                _ => {}
            }
        }
        let mut projects = serde_json::Map::new();
        let mut projects_all = Agg::default();
        for repo in checkouts.keys() {
            // A configured repo always has an entry, measured or not.
            let a = groups
                .get(&Group::Checkout(repo.clone()))
                .cloned()
                .unwrap_or_else(|| {
                    let mut a = Agg::default();
                    a.add(None, Status::Pending);
                    a
                });
            let mut j = a.json();
            j["path"] = json!(checkouts[repo].to_string_lossy());
            projects.insert(repo.clone(), j);
            projects_all.merge(&a);
        }
        total.merge(&bases_all);
        total.merge(&deps_all);
        total.merge(&live);
        let mut trash = get(&Group::Trash).json();
        trash["entries"] = json!(eligible_n + young_n);
        let mut el = eligible.json();
        el["entries"] = json!(eligible_n);
        el["reclaim_min"] = json!(eligible.fig.private);
        el["reclaim_max"] = json!(eligible.fig.allocated);
        let mut yo = young.json();
        yo["entries"] = json!(young_n);
        trash["eligible"] = el;
        trash["young"] = yo;
        trash["floor_secs"] = json!(TRASH_FLOOR.as_secs());
        trash["gc"] = json!(GC_COMMAND);
        // next-gc: what gc already queued and the purger has not finished
        // deleting (`daemon_status.purge` has the live counters).
        let mut purge = get(&Group::Purge).json();
        purge["entries"] = json!(purge_n);

        json!({
            "root": self.root.to_string_lossy(),
            "now": ts(now),
            "total": total.json(),
            "store": {
                "all": store.json(),
                "db": get(&Group::Db).json(),
                "blobs": get(&Group::Blobs).json(),
                "tmp": get(&Group::Tmp).json(),
                "other": get(&Group::StoreOther).json(),
                "trash": trash,
                "trash_purge": purge,
            },
            "bases": { "all": bases_all.json(), "repos": bases },
            "deps": { "all": deps_all.json(), "repos": deps },
            "sessions": { "all": live.json(), "list": sessions },
            // `du.checkouts`: project checkouts, outside the data root and
            // not part of `total`.
            "projects": { "all": projects_all.json(), "repos": projects },
            "savings": {
                "live": {
                    "logical": live.fig.logical,
                    "private": live.fig.private,
                    "savings": live.fig.logical.saturating_sub(live.fig.private),
                    "as_of": live.oldest.map(ts).unwrap_or(Value::Null),
                    "complete": live.pending == 0,
                },
                "cumulative": self.cumulative(),
            },
            "scan": observed.unwrap_or_else(|| self.scan_since(sweeps, last_full)),
            "took_ms": t0.elapsed().as_millis() as u64,
        })
    }

    /// [`Du::scan_json`] for figures read at `sweeps`: when a full sweep
    /// ended since, those figures may predate it, so the reply still says
    /// `running` with the earlier `last_full`; the next read reports the
    /// completion with figures that include it. A partial pass ending in
    /// between (an incidental retry) does not hold the completion back
    /// (Codex l2r2 #10); a pass stopped by a drain with a sweep owed still
    /// reads `running` (`full`/`paused`).
    fn scan_since(&self, sweeps: u64, last_full: Option<FullPass>) -> Value {
        let st = self.scan_state();
        let mut scan = Self::scan_json_locked(&st, lock(&self.cache).last_full);
        if st.sweeps != sweeps {
            scan["running"] = json!(true);
            scan["started"] = ts(st.started_ms);
            scan["last_full"] = Self::last_full_json(last_full);
        }
        scan
    }

    fn last_full_json(last_full: Option<FullPass>) -> Value {
        last_full
            .map(|f| json!({ "started": ts(f.started_ms), "ended": ts(f.ended_ms) }))
            .unwrap_or(Value::Null)
    }

    /// The scan state alone (tests; `report` uses [`Du::scan_since`]).
    #[cfg(test)]
    fn scan_json(&self) -> Value {
        let st = self.scan_state();
        Self::scan_json_locked(&st, lock(&self.cache).last_full)
    }

    fn scan_json_locked(st: &ScanState, last_full: Option<FullPass>) -> Value {
        let running = st.public_running();
        json!({
            "running": running,
            "paused": st.paused(),
            "started": if running { ts(st.started_ms) } else { Value::Null },
            "done": st.done,
            "measured_bytes": st.measured_bytes,
            "measured_files": st.measured_files,
            "queued": st.queue.len(),
            "active": st.active.len(),
            "full": st.owed(),
            "failed": st.failed.iter().map(|(k, e)| json!({ "unit": k, "error": e })).collect::<Vec<_>>(),
            "unresolved": st.unresolved.iter().map(|(k, (e, at))| json!({ "unit": k, "error": e, "at": ts(*at) })).collect::<Vec<_>>(),
            "last_full": Self::last_full_json(last_full),
        })
    }

    /// `create_ms` per session, from its `new` record.
    fn create_times(recs: &[Record]) -> HashMap<&str, u64> {
        recs.iter()
            .filter_map(|r| Some((r.session.as_str(), r.create_ms?)))
            .collect()
    }

    /// Records, latest per session, summed.
    fn cumulative(&self) -> Value {
        let recs = self.records();
        let created = Self::create_times(&recs);
        let since = recs.iter().map(|r| r.at_ms).min();
        let mut latest: HashMap<&str, &Record> = HashMap::new();
        for r in &recs {
            if r.fig.is_some() {
                latest.insert(r.session.as_str(), r);
            } else {
                latest.entry(r.session.as_str()).or_insert(r);
            }
        }
        let (mut logical, mut private, mut known, mut unknown, mut removed) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        let rm: HashSet<&str> = recs
            .iter()
            .filter(|r| r.event == "rm")
            .map(|r| r.session.as_str())
            .collect();
        // Sessions with both a measured `new` and figures: the time and size of the same set.
        let (mut timed, mut create_ms, mut timed_logical, mut timed_files) =
            (0u64, 0u64, 0u64, 0u64);
        for (s, r) in &latest {
            if rm.contains(s) {
                removed += 1;
            }
            match &r.fig {
                Some(f) => {
                    known += 1;
                    logical += f.logical;
                    private += f.private;
                    if let Some(&ms) = created.get(s) {
                        timed += 1;
                        create_ms += ms;
                        timed_logical += f.logical;
                        timed_files += f.files;
                    }
                }
                None => unknown += 1,
            }
        }
        json!({
            "since": since.map(ts).unwrap_or(Value::Null),
            "sessions": latest.len(),
            "removed": removed,
            "sized": known,
            "unsized": unknown,
            "logical": logical,
            "private": private,
            "savings": logical.saturating_sub(private),
            "before_since": "unknown",
            "timed": timed,
            "create_ms": create_ms,
            "timed_logical": timed_logical,
            "timed_files": timed_files,
        })
    }

    pub fn records(&self) -> Vec<Record> {
        match fs::read_to_string(self.records_path()) {
            Ok(t) => t
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Append one record line. Callers hold `recorded` (so a session's
    /// first-sizing record is written once even with two units in flight).
    fn append(&self, set: &mut HashSet<String>, r: &Record) {
        let _ = fs::create_dir_all(&self.dir);
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.records_path())
        {
            let mut line = serde_json::to_vec(r).unwrap_or_default();
            line.push(b'\n');
            let _ = f.write_all(&line);
        }
        set.insert(r.session.clone());
    }

    fn recorded(&self) -> MutexGuard<'_, Option<HashSet<String>>> {
        let mut g = lock(&self.recorded);
        if g.is_none() {
            *g = Some(self.records().into_iter().map(|r| r.session).collect());
        }
        g
    }

    fn session_keys(sid: &str) -> [String; 2] {
        [format!("sessions/{sid}"), format!("sessions/.repos/{sid}")]
    }

    /// After `new`: size the session first; its `new` record follows.
    pub fn on_new(self: &Arc<Self>, sid: &str) {
        self.on_new_timed(sid, None);
    }

    /// [`Du::on_new`] with the wall time `new` took; the `new` record carries it as `create_ms`.
    pub fn on_new_timed(self: &Arc<Self>, sid: &str, took: Option<Duration>) {
        let ms = took.map(|d| d.as_millis().min(u64::MAX as u128) as u64);
        lock(&self.scan).new_due.insert(sid.to_owned(), ms);
        let pass = self.drain.background("du_scan");
        let keys = Self::session_keys(sid);
        {
            let mut st = self.scan_state();
            for k in keys.iter().rev() {
                if !st.held(k) && st.queued.insert(k.clone()) {
                    st.queue.push_front(k.clone());
                }
            }
        }
        if let Some(pass) = pass {
            self.kick(pass);
        }
    }

    /// Give the trash entries `keys` that have no figures those their directory
    /// had before the rename, under its old name or in the trash before gc
    /// queued it for deletion, if they were still right ([`Retired::keeps`]).
    /// A rename keeps inode, mtime and birth time.
    fn carry(&self, units: &mut BTreeMap<String, Entry>, keys: impl Iterator<Item = String>) {
        let now = self.clock_ms();
        let mut moved = HashMap::new();
        for key in keys.filter(|k| !units.contains_key(k)) {
            let Ok(m) = fs::symlink_metadata(self.root.join(&key)) else {
                continue;
            };
            let (ino, mtime_ns) = identity(&m);
            let retired = Retired {
                mtime_ns,
                born_ms: m.created().map_or(u64::MAX, since_epoch_ms),
                retired_ms: now.saturating_sub(trash_age_ms(&self.root, &key, now)),
                key,
            };
            moved.insert(ino, retired);
        }
        if moved.is_empty() {
            return;
        }
        let mut carried = Vec::new();
        for (old, e) in units.iter() {
            for e in e.measured() {
                if let Some(dir) = moved.get(&e.ino)
                    && dir.keeps(&e, Kind::of(old))
                {
                    carried.push((dir.key.clone(), e));
                }
            }
        }
        units.extend(carried);
    }

    /// After `rm`: one `rm` record with the last cached figures, then the
    /// session's entries leave the cache. `trash` is where its directories are
    /// now; the figures move there if they are still fresh.
    pub fn on_remove(&self, sid: &str, trash: &[PathBuf]) {
        let keys = Self::session_keys(sid);
        let names = trash.iter().filter_map(|p| p.file_name()?.to_str());
        let (fig, as_of) = {
            let mut cache = lock(&self.cache);
            self.carry(&mut cache.units, names.map(|n| format!("store/trash/{n}")));
            let es: Vec<Entry> = keys.iter().filter_map(|k| cache.units.remove(k)).collect();
            if es.is_empty() {
                (None, None)
            } else {
                let mut f = Figures::zero();
                for e in &es {
                    f.add(&e.fig);
                }
                (Some(f), es.iter().map(|e| e.as_of_ms).min())
            }
        };
        {
            let mut st = self.scan_state();
            st.new_due.remove(sid);
            for k in &keys {
                st.unresolved.remove(k);
            }
        }
        let mut rec = self.recorded();
        let set = rec.get_or_insert_with(HashSet::new);
        self.append(
            set,
            &Record {
                event: "rm".into(),
                session: sid.to_owned(),
                at_ms: now_ms(),
                fig,
                as_of_ms: as_of,
                create_ms: None,
            },
        );
        drop(rec);
        self.save();
    }

    /// Hold `sids` against du (status-perf D8): their queued units leave the
    /// queue, no unit of theirs is queued or scanned while held, and a
    /// running scan of one is cancelled and waited for, up to `wait`. Past
    /// it: `Busy` (`du_cancel_timeout`), nothing held.
    pub fn hold_sessions(self: &Arc<Self>, sids: &[&str], wait: Duration) -> crate::Result<DuHold> {
        let end = Instant::now() + wait;
        let mut st = lock(&self.scan);
        for sid in sids {
            *st.holds.entry((*sid).to_owned()).or_default() += 1;
        }
        let hold = DuHold {
            du: Arc::clone(self),
            sids: sids.iter().map(|s| (*s).to_owned()).collect(),
        };
        let mine = |k: &str| session_of(k).is_some_and(|s| sids.contains(&s));
        st.queue.retain(|k| !mine(k));
        let active: HashSet<&String> = st.active.keys().collect();
        let gone: Vec<String> = st
            .queued
            .iter()
            .filter(|k| mine(k) && !active.contains(k))
            .cloned()
            .collect();
        for k in gone {
            st.queued.remove(&k);
        }
        for (k, t) in &st.active {
            if mine(k) {
                t.store(true, Ordering::SeqCst);
            }
        }
        // The raw lock (the wait below needs it): copy the counters by hand.
        self.counts.copy(&st);
        while sids.iter().any(|sid| st.scanning(sid)) {
            let now = Instant::now();
            if now >= end {
                drop(st);
                drop(hold);
                return Err(strata_types::StrataError::new(
                    strata_types::Code::Busy,
                    format!(
                        "the disk-usage scan of {} did not stop within {}s",
                        sids.join(", "),
                        wait.as_secs()
                    ),
                )
                .with_detail(json!({ "reason": "du_cancel_timeout", "sessions": sids })));
            }
            st = self
                .scan_done
                .wait_timeout(st, end - now)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        drop(st);
        Ok(hold)
    }

    /// Test-only: plant a session unit in `active` whose cancel token is never
    /// honoured by a real scan (the unit-test shape at the hold timeout). A
    /// later [`Self::hold_sessions`] wait past `wait` answers
    /// `Busy`/`du_cancel_timeout`. No effect on production builds.
    #[cfg(feature = "test-seams")]
    pub fn plant_stuck_scan_for_test(self: &Arc<Self>, sid: &str) -> Arc<AtomicBool> {
        let key = format!("sessions/{sid}");
        let token = Arc::new(AtomicBool::new(false));
        self.scan_state().active.insert(key, token.clone());
        token
    }

    /// Test-only: drop a plant from [`Self::plant_stuck_scan_for_test`] and wake
    /// any hold waiting on it.
    #[cfg(feature = "test-seams")]
    pub fn clear_stuck_scan_for_test(self: &Arc<Self>, sid: &str) {
        let key = format!("sessions/{sid}");
        self.scan_state().active.remove(&key);
        self.scan_done.notify_all();
    }

    /// Tests queue keys directly; no key is held back as stale.
    #[cfg(test)]
    fn enqueue(self: &Arc<Self>, keys: Vec<String>, full: bool) {
        self.enqueue_selected(keys, &HashSet::new(), full);
    }

    /// [`Du::enqueue`] for a read's selection. Codex l3r2 #5: `stale` (keys
    /// selected only for being past their TTL) are dropped at insertion,
    /// under the scan lock, when a full sweep ended after the selection and
    /// its [`SWEEP_IDLE`] window is open; never-measured keys still go,
    /// unless that sweep measured them after the selection.
    fn enqueue_selected(self: &Arc<Self>, keys: Vec<String>, stale: &HashSet<String>, full: bool) {
        // Cached du replies remain available while draining. They cannot
        // extend an already running pass with newly requested work.
        {
            let mut st = self.scan_state();
            if st.pass_closed {
                if full {
                    st.follow_up = Some(keys);
                }
                return;
            }
            if full {
                st.quiet_until_ms = None;
                st.idle_until_ms = None;
                // Recorded before the drain is consulted (Codex r3 #7): a
                // refresh that arrives while a drain holds the scan back is
                // kept, reported as owed (`running`, `paused`), and
                // `resume_if_queued` runs it after the drain.
                st.follow_up = Some(keys.clone());
                if !st.running {
                    // Owed but possibly paused before any pass starts: its
                    // progress counts from the request, not from 1970
                    // (Codex l2r1). A pass restamps it when it starts.
                    st.started_ms = now_ms();
                    st.reset_progress();
                }
            } else if st.quiet_until_ms.is_some_and(|t| now_ms() < t) {
                return;
            }
        }
        let Some(pass) = self.drain.background("du_scan") else {
            return;
        };
        {
            let mut st = self.scan_state();
            if st.pass_closed {
                if full {
                    st.follow_up = Some(keys);
                }
                return;
            }
            if full {
                // The recorded refresh becomes this sweep (it restamps
                // `full_started`, so `last_full.started` is at or after the
                // request). A racing pass may already have taken it.
                st.start_follow_up();
            } else {
                let idle = st.idle_until_ms.is_some_and(|t| self.clock_ms() < t);
                // Codex l3r3 #7: a key selected never-measured that a sweep
                // measured since (its write is under this same lock) is not
                // walked again inside that sweep's idle window.
                let cache = idle.then(|| lock(&self.cache));
                for k in keys {
                    if idle && stale.contains(&k) {
                        continue;
                    }
                    if cache.as_ref().is_some_and(|c| c.units.contains_key(&k)) {
                        continue;
                    }
                    if !st.held(&k) && st.queued.insert(k.clone()) {
                        st.queue.push_back(k);
                    }
                }
            }
            if st.queue.is_empty() && st.full_started.is_none() {
                return;
            }
        }
        self.kick(pass);
    }

    /// Start the scan again when a drain stopped it and left keys queued.
    /// The reconcile loop calls this every tick; it does nothing while a
    /// scan runs, while a drain is requested, or when nothing is queued.
    pub fn resume_if_queued(self: &Arc<Self>) {
        {
            let st = self.scan_state();
            if st.running
                || (st.queue.is_empty() && st.full_started.is_none() && st.follow_up.is_none())
            {
                return;
            }
        }
        if let Some(pass) = self.drain.background("du_scan") {
            self.kick(pass);
        }
    }

    /// Start the pass thread unless one runs.
    fn kick(self: &Arc<Self>, pass: crate::drain::Background) {
        {
            let mut st = self.scan_state();
            if st.running || self.stop.load(Ordering::SeqCst) {
                return;
            }
            st.running = true;
            st.pass_closed = true;
            st.started_ms = now_ms();
            st.reset_progress();
            // A refresh a stopped pass left pending becomes this pass's sweep.
            st.start_follow_up();
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("strata-du".into())
            .spawn(move || {
                let _pass = pass;
                me.pass();
            });
        if spawned.is_err() {
            let mut st = self.scan_state();
            st.running = false;
            st.pass_closed = false;
        }
    }

    /// One pass: workers drain the queue; then save and stop (or go again
    /// if keys arrived meanwhile).
    fn pass(&self) {
        worker_io();
        loop {
            std::thread::scope(|s| {
                for _ in 0..WORKERS {
                    s.spawn(|| {
                        worker_io();
                        self.work();
                    });
                }
            });
            let mut st = self.scan_state();
            if st.queue.is_empty() && !self.stop.load(Ordering::SeqCst) && st.follow_up.is_some() {
                // The sweep ended with a refresh pending. Queue it as a new
                // full sweep before anything can report the scan idle: if a
                // drain arrived meanwhile, the pass stops below with the
                // follow-up queued (`full` stays true) and
                // `resume_if_queued` runs it, so `running == false` never
                // stands for a refresh that has not run.
                self.end_sweep(&mut st);
                st.start_follow_up();
                if !self.drain.drain_requested() {
                    continue;
                }
            }
            if st.queue.is_empty() || self.stop.load(Ordering::SeqCst) {
                if !self.stop.load(Ordering::SeqCst) {
                    self.end_sweep(&mut st);
                }
                st.running = false;
                st.pass_closed = false;
                drop(st);
                self.save();
                return;
            }
            // A drain asked the pass to stop: the rest stays queued (and a
            // full pass stays open, so `last_full` is not set) until
            // `resume_if_queued` starts it again.
            if self.drain.drain_requested() {
                // A pending refresh joins the queue, so the resumed pass
                // sweeps it too.
                st.start_follow_up();
                st.running = false;
                st.pass_closed = false;
                drop(st);
                self.save();
                return;
            }
        }
    }

    /// Close the open full sweep: its `last_full` (scan lock held, then the
    /// cache lock, the documented order).
    fn end_sweep(&self, st: &mut ScanState) {
        if let Some(started) = st.full_started.take() {
            st.sweeps += 1;
            st.idle_until_ms = Some(self.clock_ms() + SWEEP_IDLE.as_millis() as u64);
            lock(&self.cache).last_full = Some(FullPass {
                started_ms: started,
                ended_ms: now_ms(),
            });
        }
    }

    fn work(&self) {
        loop {
            // A pending drain stops the pass between units; the keys left in
            // the queue are picked up again by `resume_if_queued`.
            if self.stop.load(Ordering::SeqCst) || self.drain.drain_requested() {
                return;
            }
            // Dequeue and register as active in one `scan` critical
            // section: a hold sees either a queued key or an active scan.
            let (key, token) = {
                let mut st = self.scan_state();
                let key = loop {
                    match st.queue.pop_front() {
                        Some(k) if st.held(&k) => {
                            st.queued.remove(&k);
                        }
                        Some(k) => break k,
                        None => return,
                    }
                };
                let token = Arc::new(AtomicBool::new(false));
                st.active.insert(key.clone(), token.clone());
                (key, token)
            };
            let finished = self.pass_walk(&key, &token);
            let save = {
                let mut st = self.scan_state();
                st.active.remove(&key);
                if finished {
                    st.queued.remove(&key);
                    st.done += 1;
                } else {
                    // Given up for a drain: nothing was written. The unit
                    // goes back to the front, still marked queued.
                    st.queue.push_front(key.clone());
                }
                self.scan_done.notify_all();
                let due = st.last_save.is_none_or(|t| t.elapsed() >= SAVE_EVERY);
                if due {
                    st.last_save = Some(Instant::now());
                }
                due
            };
            if save {
                self.save();
            }
        }
    }

    /// One unit of a background pass ([`Du::scan_unit_inner`] yielding to
    /// a drain).
    fn pass_walk(&self, key: &str, token: &AtomicBool) -> bool {
        #[cfg(test)]
        {
            // Cloned out first: the guard must not stay held for the walk,
            // or the workers of a test pass would run one at a time.
            let walk = lock(&self.walk).clone();
            if let Some(walk) = walk {
                return self.scan_unit_inner(key, token, true, &*walk);
            }
        }
        self.scan_unit_inner(key, token, true, &|p, stop| usage_with(p, stop))
    }

    /// Wall time (ms) as this `Du` reads it (tests skew it).
    fn clock_ms(&self) -> u64 {
        #[cfg(test)]
        let skew = self.skew_ms.load(Ordering::SeqCst);
        #[cfg(not(test))]
        let skew = 0;
        now_ms() + skew
    }

    /// Size one unit now (the pass calls this; tests call it directly).
    pub fn scan_unit(&self, key: &str) {
        self.scan_unit_with(key, &AtomicBool::new(false));
    }

    /// [`Du::scan_unit`], given up when `cancel` is set (a hold). A
    /// cancelled scan writes nothing: the cache keeps its last figures.
    fn scan_unit_with(&self, key: &str, cancel: &AtomicBool) {
        self.scan_unit_using(key, cancel, &|p, stop| usage_with(p, stop));
    }

    /// [`Du::scan_unit_with`] with the sizing function given (tests reach
    /// the walk's `NoSuchPath` branch without racing a rename).
    fn scan_unit_using(&self, key: &str, cancel: &AtomicBool, size: &SizeFn) {
        self.scan_unit_inner(key, cancel, false, size);
    }

    /// [`Du::scan_unit_using`]. With `yield_to_drain` the walk also stops
    /// when a drain is requested; that scan writes and records nothing and
    /// this returns false, so the caller can queue the unit again.
    fn scan_unit_inner(
        &self,
        key: &str,
        cancel: &AtomicBool,
        yield_to_drain: bool,
        size: &SizeFn,
    ) -> bool {
        let Some(path) = self.path_of(key) else {
            // A checkout whose repo left the config.
            self.forget_unless_cancelled(key, cancel);
            return true;
        };
        let yielded = AtomicBool::new(false);
        let stopped = || {
            if self.stop.load(Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
                return true;
            }
            if yield_to_drain && self.drain.drain_requested() {
                yielded.store(true, Ordering::SeqCst);
                return true;
            }
            false
        };
        let (ino, mtime) = match stat(&path) {
            Ok(s) => s,
            // Only a confirmed disappearance forgets the unit (status-bar
            // §11.4); any other error leaves it failed, figures kept.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.forget_unless_cancelled(key, cancel);
                return true;
            }
            Err(e) => {
                let e = strata_apfs::classify_io_error(&e, strata_apfs::IoSide::Read, &path);
                self.fail_unless_stopped(key, e.message, &stopped);
                return !yielded.load(Ordering::SeqCst);
            }
        };
        let t = Instant::now();
        match size(&path, &stopped) {
            Ok(u) => {
                // Codex l2r3 #6: a unit is fresh for its TTL from when its
                // walk ended. Stamped at the start, a walk longer than
                // MUTABLE_TTL produced figures already stale, so every poll
                // after a refresh queued it again and `scan.running` never
                // read false.
                let e = Entry {
                    fig: u.into(),
                    ino,
                    mtime_ns: mtime,
                    as_of_ms: self.clock_ms(),
                    took_ms: t.elapsed().as_millis() as u64,
                    only_child: only_child(key, &path, (ino, mtime)),
                };
                // The last cancel check and the write are one `scan`
                // critical section, serialised with a hold's registration.
                let mut st = self.scan_state();
                if cancel.load(Ordering::SeqCst) {
                    return true;
                }
                st.unresolved.remove(key);
                st.measured_bytes += e.fig.private;
                st.measured_files += e.fig.files;
                lock(&self.cache).units.insert(key.to_owned(), e);
            }
            Err(e) if e.code == strata_types::Code::NoSuchPath => {
                if !self.forget_unless_cancelled(key, cancel) {
                    return true;
                }
            }
            Err(e) => {
                self.fail_unless_stopped(key, e.message, &stopped);
                return !yielded.load(Ordering::SeqCst);
            }
        }
        if let Some(sid) = session_of(key) {
            self.maybe_record(sid);
        }
        true
    }

    /// Record a failed measurement of `key`: one more `failed` entry and its
    /// `unresolved` error. The cache keeps its last figures. Nothing when
    /// the daemon stops or a hold cancelled the scan.
    fn fail_unless_stopped(&self, key: &str, error: String, stopped: &dyn Fn() -> bool) {
        if stopped() {
            return;
        }
        let mut st = self.scan_state();
        st.failed.push_back((key.to_owned(), error.clone()));
        while st.failed.len() > MAX_FAILED {
            st.failed.pop_front();
        }
        st.unresolved.insert(key.to_owned(), (error, now_ms()));
    }

    /// Drop `key`'s cached figures (and its unresolved failure) because its
    /// root is gone (`ENOENT`), unless a hold cancelled the scan: the check
    /// and the removal are one `scan` critical section, like the insert.
    /// False when cancelled. The figures of what gc may have renamed are left
    /// to the next `report`, which finds the new name for them or drops them.
    fn forget_unless_cancelled(&self, key: &str, cancel: &AtomicBool) -> bool {
        let mut st = self.scan_state();
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        st.unresolved.remove(key);
        if !matches!(Kind::of(key), Kind::Immutable | Kind::Trash) {
            lock(&self.cache).units.remove(key);
        }
        true
    }

    /// First sizing of a session: `new` (created by this daemon) or `seen`.
    fn maybe_record(&self, sid: &str) {
        let mut rec = self.recorded();
        let set = rec.get_or_insert_with(HashSet::new);
        if set.contains(sid) {
            return;
        }
        let keys = Self::session_keys(sid);
        let (fig, as_of) = {
            let cache = lock(&self.cache);
            let mut f = Figures::zero();
            let mut as_of = u64::MAX;
            for k in &keys {
                match cache.units.get(k) {
                    Some(e) => {
                        f.add(&e.fig);
                        as_of = as_of.min(e.as_of_ms);
                    }
                    None if stat(&self.root.join(k)).is_ok() => return,
                    None => {}
                }
            }
            (f, as_of)
        };
        let new = lock(&self.scan).new_due.remove(sid);
        let event = if new.is_some() { "new" } else { "seen" };
        let create_ms = new.flatten();
        self.append(
            set,
            &Record {
                event: event.into(),
                session: sid.to_owned(),
                at_ms: now_ms(),
                fig: Some(fig),
                as_of_ms: Some(as_of),
                create_ms,
            },
        );
    }

    /// Write the cache atomically (tmp + rename).
    pub fn save(&self) {
        let bytes = {
            let c = lock(&self.cache);
            match serde_json::to_vec(&*c) {
                Ok(b) => b,
                Err(_) => return,
            }
        };
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let tmp = self
            .dir
            .join(format!(".cache.json.{}.tmp", std::process::id()));
        if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, self.cache_path()).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    /// Wait until no pass runs (tests and `--wait`); false on timeout.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if !lock(&self.scan).running {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

unsafe extern "C" {
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
    #[cfg(test)]
    fn getiopolicy_np(iotype: libc::c_int, scope: libc::c_int) -> libc::c_int;
}

/// This thread's disk I/O at utility priority (sys/resource.h:
/// IOPOL_TYPE_DISK 0, IOPOL_SCOPE_THREAD 1, IOPOL_UTILITY 4), and its CPU at
/// the utility QoS class, so a long walk gives way to interactive work.
pub(crate) fn utility_io() {
    unsafe {
        setiopolicy_np(0, 1, 4);
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

/// This thread's disk I/O and CPU at the default priority (IOPOL_DEFAULT 0,
/// QOS_CLASS_DEFAULT). The du workers use it: under utility priority the
/// kernel delays their metadata reads behind every other job on the volume
/// (backups, catch-up clones, agents' builds), so a sweep of a few thousand
/// units took hours. Set explicitly, because a thread inherits the policy of
/// the thread that spawned it. A drain still stops the pass between units.
pub(crate) fn worker_io() {
    unsafe {
        setiopolicy_np(0, 1, 0);
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_DEFAULT, 0);
    }
}

/// Where a unit goes in the queue (lower first; the sort is stable, so the
/// listing order holds within a rank). What a person looks at comes first:
/// sessions and project checkouts, then the small store units and the
/// in-progress `.name` trees, then bases and deps, and trash last: removed
/// trees nobody reads, 60 % of the 0.3.7 sweep on dsgnmac2. Within a rank a
/// never-measured unit goes before a stale one (0.3.8).
fn queue_rank(key: &str, stale: bool) -> u8 {
    let tier = if key.starts_with("sessions/") || key.starts_with(CHECKOUT_PREFIX) {
        0
    } else if key.starts_with("store/trash/") || key.starts_with("store/trash-purge/") {
        3
    } else if key.starts_with("bases/") || key.starts_with("deps/") {
        // `<top>/<repo>/<name>`: a dot-name is the mutable staging tree.
        if key.rsplit('/').next().is_some_and(|n| n.starts_with('.')) {
            1
        } else {
            2
        }
    } else {
        1
    };
    tier * 2 + u8::from(stale)
}

/// How a unit is sized: [`usage_with`] outside tests.
type SizeFn = dyn Fn(&Path, &dyn Fn() -> bool) -> crate::Result<Usage>;

/// Test only: a [`SizeFn`] a background pass can share ([`Du::walk`]).
#[cfg(test)]
type PassWalk = dyn Fn(&Path, &dyn Fn() -> bool) -> crate::Result<Usage> + Send + Sync;

#[cfg(test)]
mod tests {
    use std::os::macos::fs::FileTimesExt;

    use super::*;

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let td = tempfile::Builder::new()
            .prefix("strata-du")
            .tempdir()
            .unwrap();
        let p = fs::canonicalize(td.path()).unwrap();
        (td, p)
    }

    fn file(p: &Path, n: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![7u8; n]).unwrap();
    }

    fn layout(root: &Path) {
        file(&root.join("store/store.db"), 8192);
        file(&root.join("store/blobs/ab/abcd"), 5000);
        file(&root.join("store/tmp/x"), 10);
        let old = now_ms() - 2 * 3600 * 1000;
        file(
            &root.join(format!("store/trash/{old}-{}/a", "1".repeat(32))),
            40_000,
        );
        file(
            &root.join(format!("store/trash/{}-{}/a", now_ms(), "2".repeat(32))),
            20_000,
        );
        file(&root.join("bases/app/t1/d1/f"), 3000);
        file(&root.join("deps/app/s1/node_modules/m.js"), 1000);
        file(&root.join("sessions/s-aaaaaaaa/app/f"), 3000);
        file(&root.join("sessions/.repos/s-aaaaaaaa/app.git/HEAD"), 30);
    }

    /// Move `key` into the trash as gc and `rm` do, retired at `at_ms`; its
    /// new key.
    fn retire(root: &Path, key: &str, at_ms: u64) -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let to = format!("store/trash/{at_ms}-{n:032x}");
        fs::create_dir_all(root.join("store/trash")).unwrap();
        fs::rename(root.join(key), root.join(&to)).unwrap();
        to
    }

    /// Make the directory `key` an hour old.
    fn age(root: &Path, key: &str) {
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        let times = fs::FileTimes::new().set_created(hour_ago);
        let dir = fs::File::open(root.join(key)).unwrap();
        dir.set_times(times).unwrap();
    }

    /// The logical size on record for `key`.
    fn size_of(du: &Du, key: &str) -> Option<u64> {
        lock(&du.cache).units.get(key).map(|e| e.fig.logical)
    }

    #[test]
    fn units_cover_the_layout() {
        let (_td, root) = tmp();
        layout(&root);
        let keys: Vec<(String, Kind)> = list_units(&root)
            .units
            .into_iter()
            .map(|u| (u.key, u.kind))
            .collect();
        let k = |s: &str| keys.iter().find(|(k, _)| k == s).map(|(_, kind)| *kind);
        assert_eq!(k("store/store.db"), Some(Kind::Always));
        assert_eq!(k("store/blobs/ab"), Some(Kind::Immutable));
        assert_eq!(k("store/tmp"), Some(Kind::Mutable));
        assert_eq!(k("bases/app/t1"), Some(Kind::Immutable));
        assert_eq!(k("deps/app/s1"), Some(Kind::Immutable));
        assert_eq!(k("sessions/s-aaaaaaaa"), Some(Kind::Mutable));
        assert_eq!(k("sessions/.repos/s-aaaaaaaa"), Some(Kind::Mutable));
        let trash = |(k, kind): &&(String, Kind)| {
            assert_eq!(k.starts_with("store/trash/"), *kind == Kind::Trash, "{k}");
            *kind == Kind::Trash
        };
        assert_eq!(keys.iter().filter(trash).count(), 2);
    }

    /// Where a comparison runs its checks counts as temporary, and never as a
    /// session, whose first line in `sessions.jsonl` would stay for good.
    #[test]
    fn the_place_of_a_comparison_is_no_session() {
        let (_td, root) = tmp();
        layout(&root);
        file(&root.join(strata_publish::BENCH_DIR).join("app/f"), 5000);
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let r = du.report(false);
        assert_eq!(r["store"]["tmp"]["logical"], 5010, "{r}");
        let sessions: Vec<&Value> = r["sessions"]["list"].as_array().unwrap().iter().collect();
        assert_eq!(sessions.len(), 1, "{r}");
        assert_eq!(sessions[0]["session"], "s-aaaaaaaa");
        let recorded: Vec<String> = du.records().into_iter().map(|r| r.session).collect();
        assert_eq!(recorded, ["s-aaaaaaaa"]);
    }

    #[test]
    fn purge_queue_is_listed_and_sized_apart_from_trash() {
        let (_td, root) = tmp();
        layout(&root);
        file(
            &root.join(format!("store/trash-purge/1000-{}/a", "3".repeat(32))),
            7_000,
        );
        file(
            &root.join(format!("store/trash-purge/1000-{}/b", "4".repeat(32))),
            1_000,
        );
        let keys: Vec<Unit> = list_units(&root).units;
        assert_eq!(
            keys.iter()
                .filter(|u| u.key.starts_with("store/trash-purge/") && u.group == Group::Purge)
                .count(),
            2
        );
        assert_eq!(
            keys.iter().filter(|u| u.group == Group::Trash).count(),
            2,
            "the queue is not trash"
        );
        let du = Du::open(&root);
        du.report(true);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let r = du.report(false);
        let q = &r["store"]["trash_purge"];
        assert_eq!(q["entries"], 2, "{r}");
        assert_eq!(q["logical"], 8_000, "{q}");
        assert_eq!(r["store"]["trash"]["entries"], 2, "trash is unchanged: {r}");
        // the queue counts toward the store total
        let all = r["store"]["all"]["logical"].as_u64().unwrap();
        assert!(all >= 8192 + 5000 + 10 + 60_000 + 8_000, "{all}");
    }

    #[test]
    fn status_follows_inode_mtime_and_ttl() {
        let e = Entry {
            fig: Figures::zero(),
            ino: 5,
            mtime_ns: 100,
            as_of_ms: 1_000_000,
            took_ms: 0,
            only_child: None,
        };
        let t = 1_000_000;
        assert_eq!(status(None, Kind::Immutable, 5, 100, t), Status::Pending);
        assert_eq!(status(Some(&e), Kind::Immutable, 5, 100, t), Status::Fresh);
        assert_eq!(
            status(Some(&e), Kind::Immutable, 6, 100, t),
            Status::Stale,
            "new inode"
        );
        assert_eq!(
            status(Some(&e), Kind::Immutable, 5, 101, t),
            Status::Stale,
            "mtime moved"
        );
        let later = t + MUTABLE_TTL.as_millis() as u64 + 1;
        assert_eq!(
            status(Some(&e), Kind::Mutable, 5, 100, later),
            Status::Stale,
            "mutable TTL"
        );
        assert_eq!(
            status(Some(&e), Kind::Immutable, 5, 100, later),
            Status::Fresh
        );
        let much_later = t + IMMUTABLE_TTL.as_millis() as u64 + 1;
        assert_eq!(
            status(Some(&e), Kind::Immutable, 5, 100, much_later),
            Status::Stale,
            "immutable TTL"
        );
        // Trash: no figures is no reason to scan, and figures stay valid.
        assert_eq!(status(None, Kind::Trash, 5, 100, t), Status::Unmeasured);
        assert_eq!(
            status(Some(&e), Kind::Trash, 5, 101, much_later),
            Status::Fresh
        );
    }

    /// 0.3.8: an immutable unit whose root is unchanged stays fresh for a
    /// week (it was a day), so a sweep longer than a day no longer starts
    /// over; mutable units keep their ten minutes, and a changed root is
    /// stale at once.
    #[test]
    fn immutable_units_stay_fresh_for_a_week_mutable_ones_do_not() {
        let e = Entry {
            fig: Figures::zero(),
            ino: 5,
            mtime_ns: 100,
            as_of_ms: 1_000_000,
            took_ms: 0,
            only_child: None,
        };
        let day = 24 * 3600 * 1000;
        let at = |d: u64, extra: u64| 1_000_000 + d * day + extra;
        assert_eq!(IMMUTABLE_TTL, Duration::from_secs(7 * 24 * 3600));
        for d in [1, 3, 6] {
            assert_eq!(
                status(Some(&e), Kind::Immutable, 5, 100, at(d, 0)),
                Status::Fresh,
                "{d} days"
            );
        }
        assert_eq!(
            status(Some(&e), Kind::Immutable, 5, 100, at(7, 1)),
            Status::Stale
        );
        assert_eq!(
            status(Some(&e), Kind::Immutable, 5, 101, at(0, 1)),
            Status::Stale,
            "mtime moved"
        );
        assert_eq!(
            status(Some(&e), Kind::Mutable, 5, 100, at(0, 601_000)),
            Status::Stale
        );
    }

    /// The same through `report`: after three days only the mutable units
    /// (sessions, `store/tmp`) are queued again; after eight days the bases
    /// and deps are too, behind them (queue order), but never the trash.
    #[test]
    fn a_read_requeues_immutable_units_only_after_a_week() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        du.report(true);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let day = 24 * 3600 * 1000u64;
        let stale_of = |r: &Value, group: &str, name: &str| {
            r[group]["repos"][name]["stale"].as_u64().unwrap_or(0)
        };
        // Three days on, past the sweep's idle window.
        du.skew_ms.fetch_add(3 * day, Ordering::SeqCst);
        let r = du.report(false);
        assert_eq!(stale_of(&r, "bases", "app"), 0, "{}", r["bases"]);
        assert_eq!(stale_of(&r, "deps", "app"), 0, "{}", r["deps"]);
        assert!(
            r["sessions"]["all"]["stale"].as_u64().unwrap_or(0) > 0,
            "{}",
            r["sessions"]
        );
        assert!(du.wait_idle(Duration::from_secs(30)));
        // Eight days on: the immutable ones are due too, after the mutable.
        du.skew_ms.fetch_add(5 * day, Ordering::SeqCst);
        du.scan_state().running = true; // no pass thread: read the queue
        let r = du.report(false);
        assert_eq!(stale_of(&r, "bases", "app"), 1, "{}", r["bases"]);
        assert_eq!(stale_of(&r, "deps", "app"), 1, "{}", r["deps"]);
        let st = du.scan_state();
        let keys: Vec<&String> = st.queue.iter().collect();
        let pos = |p: &str| keys.iter().position(|k| k.starts_with(p));
        assert!(
            pos("sessions/").unwrap() < pos("bases/").unwrap(),
            "{keys:?}"
        );
        assert_eq!(pos("store/trash/"), None, "{keys:?}");
    }

    #[test]
    fn report_queues_scans_then_answers_from_the_cache() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let r = du.report(false);
        // the db is live; everything else but trash is pending on the first call
        assert!(r["store"]["db"]["logical"].as_u64().unwrap() >= 8192);
        assert!(r["total"]["pending"].as_u64().unwrap() > 0);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let r = du.report(false);
        assert_eq!(r["total"]["pending"], 0, "{r}");
        assert_eq!(r["total"]["stale"], 0, "{r}");
        assert!(r["total"]["as_of"].is_string());
        assert_eq!(r["bases"]["repos"]["app"]["logical"], 3000);
        assert_eq!(r["deps"]["repos"]["app"]["logical"], 1000);
        let s = &r["sessions"]["list"][0];
        assert_eq!(s["session"], "s-aaaaaaaa");
        assert_eq!(s["logical"], 3030);
        // Scan completion precedes the worker's final save. Persist the
        // complete cache explicitly before testing the disk representation.
        du.save();
        let c: CacheFile = serde_json::from_slice(&fs::read(du.cache_path()).unwrap()).unwrap();
        assert!(c.units.contains_key("bases/app/t1"));
        // older sessions get a `seen` record on first sizing
        let recs = du.records();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].event, "seen");
    }

    /// A read counts trash without figures and leaves it alone: nothing is
    /// queued, pending or stale for it, now or later. A refresh sizes it.
    #[test]
    fn only_a_refresh_sizes_trash() {
        let (_td, root) = tmp();
        layout(&root);
        let queued = format!("store/trash-purge/1000-{}/a", "3".repeat(32));
        file(&root.join(queued), 7_000);
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let r = du.report(false);
        let trash = &r["store"]["trash"];
        for (figures, unmeasured) in [
            (trash, 2),
            (&trash["eligible"], 1),
            (&trash["young"], 1),
            (&r["store"]["trash_purge"], 1),
            (&r["store"]["all"], 3),
            (&r["total"], 3),
        ] {
            assert_eq!(figures["unmeasured"], unmeasured, "{figures}");
            assert_eq!(figures["pending"], 0, "{figures}");
            assert_eq!(figures["stale"], 0, "{figures}");
            assert_eq!(figures["complete"], true, "{figures}");
        }
        assert_eq!(
            (&trash["logical"], &trash["as_of"]),
            (&json!(0), &Value::Null)
        );
        assert_eq!(r["sessions"]["all"]["unmeasured"], 0);
        assert_eq!(r["scan"]["running"], false, "{}", r["scan"]);

        du.report(true);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let trash = du.report(false)["store"]["trash"].clone();
        assert_eq!(trash["eligible"]["logical"], 40_000, "{trash}");
        assert_eq!(trash["young"]["logical"], 20_000, "{trash}");
        // Two months on the figures are as good as new, and only theirs is
        // the old date.
        let days = 60 * 24 * 3600 * 1000;
        du.skew_ms.fetch_add(days, Ordering::SeqCst);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let r = du.report(false);
        assert_eq!(r["total"]["stale"], 0, "{r}");
        let as_of = |figures: &Value| {
            let at = figures["as_of"].as_str().unwrap();
            strata_types::serde_rfc3339::parse(at).unwrap()
        };
        let moved = Duration::from_millis(days / 2);
        for sum in [&r["store"]["all"], &r["total"]] {
            assert!(as_of(sum) > as_of(&r["store"]["trash"]) + moved, "{sum}");
        }
        let trash = &r["store"]["trash"];
        assert_eq!(trash["unmeasured"], 0, "{trash}");
        assert_eq!(trash["stale"], 0, "{trash}");
        assert_eq!(trash["entries"], 2);
        assert_eq!(trash["logical"], 60_000);
        assert_eq!(trash["eligible"]["entries"], 2, "both are old by now");
        assert!(trash["eligible"]["reclaim_max"].as_u64().unwrap() >= 60_000);
        assert_eq!(trash["gc"], GC_COMMAND);
        assert_eq!(r["store"]["trash_purge"]["logical"], 7_000);
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// What could not be measured is tried again after `FAILED_RETRY` by a
    /// plain read, also what such a read would not have queued by itself: trash,
    /// and a unit whose older figures are still fresh.
    #[test]
    fn a_failed_measurement_is_retried_whatever_the_unit() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let fail = |_: &Path, _: &dyn Fn() -> bool| -> crate::Result<Usage> {
            Err(strata_types::StrataError::new(
                strata_types::Code::Unknown,
                "EIO",
            ))
        };
        let trash: Vec<Unit> = list_units(&root)
            .units
            .into_iter()
            .filter(|u| u.kind == Kind::Trash)
            .collect();
        let (failed, other, base) = (&trash[0].key, &trash[1].key, "bases/app/t1");
        for key in [failed, base] {
            du.scan_unit_using(key, &AtomicBool::new(false), &fail);
        }
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert_eq!(units_of(&du.scan_json()["unresolved"]), [base, failed]);

        let later = FAILED_RETRY + Duration::from_secs(60);
        du.skew_ms.store(later.as_millis() as u64, Ordering::SeqCst);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(units_of(&du.scan_json()["unresolved"]).is_empty());
        assert!(size_of(&du, failed).is_some());
        assert_eq!(size_of(&du, other), None, "nobody asked for this one");
    }

    /// A directory keeps its figures when `rm` or gc renames it into the
    /// trash, and again when gc queues it for deletion. A base generation is
    /// one level below its unit.
    #[test]
    fn figures_follow_a_directory_into_the_trash() {
        let (_td, root) = tmp();
        layout(&root);
        age(&root, "sessions/s-aaaaaaaa");
        age(&root, "sessions/.repos/s-aaaaaaaa");
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let measured = lock(&du.cache).units.clone();

        // As a publish does in the session's root.
        let staging = root.join("sessions/s-aaaaaaaa/.strata-publish-app-1");
        fs::create_dir(&staging).unwrap();
        fs::remove_dir(&staging).unwrap();
        let workspaces = retire(&root, "sessions/s-aaaaaaaa", now_ms());
        let shadows = retire(&root, "sessions/.repos/s-aaaaaaaa", now_ms());
        du.on_remove("s-aaaaaaaa", &[root.join(&workspaces), root.join(&shadows)]);
        assert_eq!(size_of(&du, &workspaces), Some(3000));
        assert_eq!(size_of(&du, &shadows), Some(30));

        let deps = retire(&root, "deps/app/s1", now_ms());
        let base = retire(&root, "bases/app/t1/d1", now_ms());
        fs::remove_dir(root.join("bases/app/t1")).unwrap();
        // A sweep that had them queued finds them gone.
        du.scan_unit("deps/app/s1");
        du.scan_unit("bases/app/t1");
        let r = du.report(false);
        // The two entries of `layout` were in the trash from the start.
        assert_eq!(r["store"]["trash"]["unmeasured"], 2, "{r}");
        assert_eq!(r["store"]["trash"]["logical"], 3000 + 30 + 1000 + 3000);
        assert_eq!(size_of(&du, &base), Some(3000));
        // Carried, not measured again.
        assert_eq!(lock(&du.cache).units[&deps], measured["deps/app/s1"]);

        let queued = deps.replace("trash", "trash-purge");
        fs::create_dir_all(root.join("store/trash-purge")).unwrap();
        fs::rename(root.join(&deps), root.join(&queued)).unwrap();
        let r = du.report(false);
        assert_eq!(r["store"]["trash_purge"]["unmeasured"], 0, "{r}");
        assert_eq!(size_of(&du, &queued), Some(1000));
        assert_eq!(size_of(&du, &deps), None);
        assert_eq!(size_of(&du, "deps/app/s1"), None);
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// A session measured right after `new` was almost empty then. Unless it
    /// went right away, that is not its size in the trash, however fresh.
    #[test]
    fn the_first_figures_of_a_session_do_not_follow_into_the_trash() {
        let (_td, root) = tmp();
        let keys = ["sessions/s-aaaaaaaa", "sessions/s-bbbbbbbb"];
        for key in keys {
            file(&root.join(key).join("app/f"), 3000);
        }
        age(&root, keys[1]);
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let minutes = |n: u64| now_ms() + n * 60_000;
        du.skew_ms.store(8 * 60_000, Ordering::SeqCst);
        let [young, old] = keys.map(|key| {
            let trash = retire(&root, key, minutes(8));
            du.on_remove(session_of(key).unwrap(), &[root.join(&trash)]);
            trash
        });
        assert_eq!(size_of(&du, &young), None);
        assert_eq!(size_of(&du, &old), Some(3000));
    }

    /// Figures that had expired when the directory was retired, or that are from
    /// before its root changed, say nothing about what is in the trash. How long
    /// ago the directory was retired is no matter. A base tree with several
    /// generations has no figures for one.
    #[test]
    fn expired_figures_do_not_follow_into_the_trash() {
        let (_td, root) = tmp();
        layout(&root);
        age(&root, "sessions/s-aaaaaaaa");
        file(&root.join("bases/app/t2/d1/f"), 10);
        file(&root.join("bases/app/t2/d2/f"), 20);
        file(&root.join("deps/app/s2/f"), 40);
        file(&root.join("deps/app/s3/f"), 80);
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        file(&root.join("deps/app/s3/late"), 80);
        let after = |ttl: Duration| now_ms() + ttl.as_millis() as u64 + 60_000;
        du.skew_ms
            .store(after(IMMUTABLE_TTL) - now_ms(), Ordering::SeqCst);

        let session = retire(&root, "sessions/s-aaaaaaaa", after(MUTABLE_TTL));
        du.on_remove("s-aaaaaaaa", &[root.join(&session)]);
        let early = retire(&root, "deps/app/s1", after(MUTABLE_TTL));
        let late = retire(&root, "deps/app/s2", after(IMMUTABLE_TTL));
        let changed = retire(&root, "deps/app/s3", now_ms());
        let one_of_two = retire(&root, "bases/app/t2/d1", now_ms());
        du.report(false);
        assert_eq!(size_of(&du, &session), None);
        assert_eq!(size_of(&du, &early), Some(1000));
        assert_eq!(size_of(&du, &late), None);
        assert_eq!(size_of(&du, &changed), None);
        assert_eq!(size_of(&du, &one_of_two), None);
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// Nothing measures trash a second time, so its figures must not get
    /// lost when a directory is retired while a report is under way.
    #[test]
    fn a_report_loses_no_figures_of_what_is_retired_meanwhile() {
        const N: usize = 150;
        let (_td, root) = tmp();
        let sid = |n: usize| format!("s-{n:08}");
        for n in 0..N {
            file(&root.join(format!("deps/app/s{n}/f")), 100);
            file(&root.join(format!("sessions/{}/app/f", sid(n))), 100);
            age(&root, &format!("sessions/{}", sid(n)));
        }
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(60)));
        std::thread::scope(|s| {
            let retiring = s.spawn(|| {
                for n in 0..N {
                    retire(&root, &format!("deps/app/s{n}"), now_ms());
                    let session = retire(&root, &format!("sessions/{}", sid(n)), now_ms());
                    du.on_remove(&sid(n), &[root.join(session)]);
                }
            });
            while !retiring.is_finished() {
                du.report(false);
            }
        });
        let trash = du.report(false)["store"]["trash"].clone();
        assert_eq!(trash["entries"], 2 * N, "{trash}");
        assert_eq!(trash["unmeasured"], 0, "{trash}");
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// Review P1-4: `report` (cache, then scan) against `scan_json` and
    /// the pass end (scan, then cache) deadlocked. Hammer both.
    #[test]
    fn session_of_decodes_unit_keys() {
        assert_eq!(session_of("sessions/s-a"), Some("s-a"));
        assert_eq!(session_of("sessions/.repos/s-a"), Some("s-a"));
        assert_eq!(session_of("sessions/s-a/app"), Some("s-a"));
        assert_eq!(session_of("sessions/.repos/s-a/app.git"), Some("s-a"));
        assert_eq!(session_of("sessions/.repos"), None);
        assert_eq!(session_of(strata_publish::BENCH_DIR), None);
        assert_eq!(session_of("sessions/"), None);
        assert_eq!(session_of("store/tmp"), None);
        assert_eq!(session_of("bases/app/t1"), None);
    }

    #[test]
    fn a_hold_unqueues_and_blocks_its_session_until_released() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        // No pass runs: units are queued by hand.
        {
            let mut st = lock(&du.scan);
            st.running = true;
            for k in [
                "sessions/s-aaaaaaaa",
                "sessions/.repos/s-aaaaaaaa",
                "store/tmp",
            ] {
                st.queued.insert(k.to_owned());
                st.queue.push_back(k.to_owned());
            }
        }
        let hold = du
            .hold_sessions(&["s-aaaaaaaa"], Duration::from_millis(10))
            .unwrap();
        {
            let st = lock(&du.scan);
            assert_eq!(
                st.queue.iter().map(String::as_str).collect::<Vec<_>>(),
                ["store/tmp"]
            );
            assert!(!st.queued.contains("sessions/s-aaaaaaaa"));
        }
        du.on_new("s-aaaaaaaa");
        du.enqueue(
            vec!["sessions/s-aaaaaaaa".into(), "bases/app/t1".into()],
            false,
        );
        {
            let st = lock(&du.scan);
            assert!(
                !st.queued.contains("sessions/s-aaaaaaaa")
                    && !st.queued.contains("sessions/.repos/s-aaaaaaaa")
            );
            assert!(st.queued.contains("bases/app/t1"));
        }
        drop(hold);
        assert!(lock(&du.scan).holds.is_empty());
        du.enqueue(vec!["sessions/s-aaaaaaaa".into()], false);
        assert!(lock(&du.scan).queued.contains("sessions/s-aaaaaaaa"));
        lock(&du.scan).running = false;
    }

    #[test]
    fn a_read_never_extends_a_pass_in_flight() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        // A pass thread is working on what it was started with.
        {
            let mut st = du.scan_state();
            st.running = true;
            st.pass_closed = true;
        }
        du.enqueue(vec!["bases/app/t1".into(), "store/tmp".into()], true);
        {
            let st = lock(&du.scan);
            assert!(
                st.queue.is_empty() && st.queued.is_empty(),
                "nothing appended"
            );
            assert!(
                st.full_started.is_none(),
                "a refresh does not reopen the pass"
            );
            assert_eq!(
                st.follow_up.as_deref(),
                Some(&["bases/app/t1".to_owned(), "store/tmp".to_owned()][..]),
                "but it is kept for one follow-up sweep"
            );
        }
        // The pass's own sweep ends: the follow-up starts as a new full sweep.
        {
            let mut st = du.scan_state();
            st.start_follow_up();
            assert!(st.follow_up.is_none());
            assert!(st.full_started.is_some());
            assert_eq!(st.queue.len(), 2);
            st.queue.clear();
            st.queued.clear();
            st.full_started = None;
        }
        // Once it ends, the next read starts a new pass with the due units.
        {
            let mut st = du.scan_state();
            st.pass_closed = false;
        }
        du.enqueue(vec!["store/tmp".into()], false);
        assert!(lock(&du.scan).queued.contains("store/tmp"));
        lock(&du.scan).running = false;
    }

    #[test]
    fn cancel_drops_a_pending_refresh() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        du.scan_state().follow_up = Some(vec!["store/tmp".into()]);
        du.cancel_scan();
        assert!(lock(&du.scan).follow_up.is_none());
    }

    #[test]
    fn cancel_empties_the_queue_keeps_the_figures_and_quiets_reads() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let token = Arc::new(AtomicBool::new(false));
        {
            let mut st = du.scan_state();
            st.running = true;
            st.started_ms = now_ms() - 5_000;
            st.done = 2;
            st.full_started = Some(1);
            for k in ["store/tmp", "bases/app/t1"] {
                st.queued.insert(k.to_owned());
                st.queue.push_back(k.to_owned());
            }
            st.queued.insert("sessions/s-aaaaaaaa".into());
            st.active
                .insert("sessions/s-aaaaaaaa".into(), token.clone());
        }
        let row = du.progress_row().expect("a pass runs");
        assert_eq!(
            (row["done"].as_u64(), row["total"].as_u64()),
            (Some(2), Some(5))
        );
        assert!(row["elapsed_ms"].as_u64().unwrap() >= 5_000);
        assert_eq!(row["cancel"], "cancel");
        let reply = du.cancel_scan();
        assert_eq!(reply, json!({"cancelled": true, "dropped": 2}));
        assert!(
            token.load(Ordering::SeqCst),
            "the running unit scan is given up"
        );
        {
            let st = lock(&du.scan);
            assert!(st.queue.is_empty() && st.full_started.is_none());
            assert_eq!(
                st.queued.len(),
                1,
                "the active unit stays until its worker ends"
            );
        }
        // Reads queue nothing for a while; an explicit refresh still does.
        {
            let mut st = du.scan_state();
            st.running = false;
            st.active.clear();
            st.queued.clear();
        }
        du.enqueue(vec!["store/tmp".into()], false);
        assert!(lock(&du.scan).queue.is_empty(), "quiet after a cancel");
        assert!(du.progress_row().is_none());
        lock(&du.scan).running = true;
        du.enqueue(vec!["store/tmp".into()], true);
        assert!(
            lock(&du.scan).queued.contains("store/tmp"),
            "a refresh ends the quiet"
        );
        assert!(lock(&du.scan).quiet_until_ms.is_none());
        lock(&du.scan).running = false;
    }

    #[test]
    fn a_pass_ends_after_one_sweep_and_the_next_read_starts_another() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        du.enqueue(vec!["store/tmp".into()], false);
        let deadline = Instant::now() + Duration::from_secs(30);
        while du.scan_state().running {
            assert!(Instant::now() < deadline, "the pass ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        let st = lock(&du.scan);
        assert!(!st.pass_closed && st.queue.is_empty());
        drop(st);
        lock(&du.cache).units.clear();
        du.enqueue(vec!["store/tmp".into()], false);
        let deadline = Instant::now() + Duration::from_secs(30);
        while du.scan_state().running {
            assert!(Instant::now() < deadline, "the second pass ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(lock(&du.cache).units.contains_key("store/tmp"));
    }

    #[test]
    fn a_hold_cancels_the_running_scan_and_waits_for_it() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let key = "sessions/s-aaaaaaaa".to_owned();
        let token = Arc::new(AtomicBool::new(false));
        lock(&du.scan).active.insert(key.clone(), token.clone());
        let other = Arc::new(AtomicBool::new(false));
        lock(&du.scan)
            .active
            .insert("store/tmp".into(), other.clone());
        // Nobody ends the scan: Busy, the token set, nothing left held.
        let e = du
            .hold_sessions(&["s-aaaaaaaa"], Duration::from_millis(50))
            .err()
            .unwrap();
        assert_eq!(e.code, strata_types::Code::Busy);
        assert_eq!(e.detail.as_ref().unwrap()["reason"], "du_cancel_timeout");
        assert!(token.load(Ordering::SeqCst));
        assert!(
            !other.load(Ordering::SeqCst),
            "another unit's scan is left alone"
        );
        assert!(lock(&du.scan).holds.is_empty());
        // The scan ends while the hold waits: the hold is granted.
        token.store(false, Ordering::SeqCst);
        let d2 = du.0.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let st = &mut lock(&d2.scan);
            st.active.remove("sessions/s-aaaaaaaa");
            d2.scan_done.notify_all();
        });
        let hold = du
            .hold_sessions(&["s-aaaaaaaa"], Duration::from_secs(5))
            .unwrap();
        assert!(token.load(Ordering::SeqCst));
        t.join().unwrap();
        // A new scan's token is not touched by the release.
        let fresh = Arc::new(AtomicBool::new(false));
        lock(&du.scan)
            .active
            .insert("sessions/.repos/s-bbbbbbbb".into(), fresh.clone());
        drop(hold);
        assert!(!fresh.load(Ordering::SeqCst));
    }

    #[test]
    fn a_cancelled_scan_keeps_the_last_figures() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let key = "sessions/s-aaaaaaaa";
        du.scan_unit(key);
        let before = lock(&du.cache).units.get(key).copied().unwrap();
        file(&root.join("sessions/s-aaaaaaaa/app/g"), 50_000);
        du.scan_unit_with(key, &AtomicBool::new(true));
        assert_eq!(
            lock(&du.cache).units.get(key).copied().unwrap().fig.logical,
            before.fig.logical
        );
        assert!(lock(&du.scan).failed.is_empty(), "a cancel is no failure");
        du.scan_unit(key);
        assert!(lock(&du.cache).units.get(key).copied().unwrap().fig.logical > before.fig.logical);
    }

    #[test]
    fn a_cancelled_scan_of_a_gone_root_keeps_the_last_figures() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let key = "sessions/s-aaaaaaaa";
        du.scan_unit(key);
        assert!(lock(&du.cache).units.contains_key(key));
        std::fs::rename(root.join(key), root.join("sessions/gone")).unwrap();
        du.scan_unit_with(key, &AtomicBool::new(true));
        assert!(
            lock(&du.cache).units.contains_key(key),
            "a cancelled scan removes nothing"
        );
        du.scan_unit(key);
        assert!(!lock(&du.cache).units.contains_key(key));
    }

    #[test]
    fn a_root_gone_mid_walk_is_forgotten_unless_cancelled() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let key = "sessions/s-aaaaaaaa";
        du.scan_unit(key);
        assert!(lock(&du.cache).units.contains_key(key));
        // The root stats, then the walk finds it gone (`NoSuchPath`).
        let gone = |_: &Path, _: &dyn Fn() -> bool| -> crate::Result<Usage> {
            Err(strata_types::StrataError::new(
                strata_types::Code::NoSuchPath,
                "gone mid walk",
            ))
        };
        du.scan_unit_using(key, &AtomicBool::new(true), &gone);
        assert!(
            lock(&du.cache).units.contains_key(key),
            "a cancelled scan removes nothing"
        );
        assert!(lock(&du.scan).failed.is_empty(), "NoSuchPath is no failure");
        du.scan_unit_using(key, &AtomicBool::new(false), &gone);
        assert!(
            !lock(&du.cache).units.contains_key(key),
            "not cancelled: forgotten"
        );
        assert!(lock(&du.scan).failed.is_empty());
    }

    fn units_of(v: &Value) -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|u| u["unit"].as_str().unwrap().to_owned())
            .collect()
    }

    /// status-bar §11.4: one `unresolved` entry per failing unit, with its
    /// latest error; it goes when the unit is measured or disappears, while
    /// `failed` keeps every attempt.
    #[test]
    fn unresolved_is_one_entry_per_unit_until_measured_or_gone() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let fail = |_: &Path, _: &dyn Fn() -> bool| -> crate::Result<Usage> {
            Err(strata_types::StrataError::new(
                strata_types::Code::Unknown,
                "EIO",
            ))
        };
        let go = AtomicBool::new(false);
        let (base, ses, shadow) = (
            "bases/app/t1",
            "sessions/s-aaaaaaaa",
            "sessions/.repos/s-aaaaaaaa",
        );
        du.scan_unit_using(base, &go, &fail);
        du.scan_unit_using(base, &go, &fail);
        du.scan_unit_using(ses, &go, &fail);
        let scan = du.scan_json();
        assert_eq!(scan["failed"].as_array().unwrap().len(), 3, "{scan}");
        assert_eq!(units_of(&scan["unresolved"]), [base, ses], "{scan}");
        assert_eq!(scan["unresolved"][0]["error"], "EIO");
        assert!(
            strata_types::serde_rfc3339::parse(scan["unresolved"][0]["at"].as_str().unwrap())
                .is_ok()
        );
        assert_eq!(du.counts()["unresolved_n"], 2);
        // A cancelled attempt is no failure and resolves nothing.
        du.scan_unit_using(base, &AtomicBool::new(true), &fail);
        du.scan_unit_with(base, &AtomicBool::new(true));
        assert_eq!(units_of(&du.scan_json()["unresolved"]), [base, ses]);
        // Measured: resolved; the history stays.
        du.scan_unit(base);
        let scan = du.scan_json();
        assert_eq!(units_of(&scan["unresolved"]), [ses], "{scan}");
        assert_eq!(scan["failed"].as_array().unwrap().len(), 3);
        assert_eq!(du.counts()["unresolved_n"], 1);
        // Gone when its scan finds the root missing.
        du.scan_unit_using(base, &go, &fail);
        fs::remove_dir_all(root.join(base)).unwrap();
        du.scan_unit(base);
        assert_eq!(units_of(&du.scan_json()["unresolved"]), [ses]);
        // Gone when the listing no longer has it.
        fs::remove_dir_all(root.join(ses)).unwrap();
        du.report(false);
        assert!(units_of(&du.scan_json()["unresolved"]).is_empty());
        assert_eq!(du.counts()["unresolved_n"], 0);
        // (The pass `report` started measures the rest; let it end.)
        assert!(du.wait_idle(Duration::from_secs(30)));
        // Gone with its session's `rm`.
        du.scan_unit_using(shadow, &go, &fail);
        assert_eq!(units_of(&du.scan_json()["unresolved"]), [shadow]);
        du.on_remove("s-aaaaaaaa", &[]);
        assert!(units_of(&du.scan_json()["unresolved"]).is_empty());
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// `dir` at mode 000 until dropped: listing it and `lstat` through it
    /// fail with `EACCES`.
    struct Locked(PathBuf);

    impl Locked {
        fn new(dir: &Path) -> Locked {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
            Locked(dir.to_path_buf())
        }
    }

    impl Drop for Locked {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    /// status-bar §11.4: a unit root that cannot be `lstat`ed for a reason
    /// other than `ENOENT` is not gone. Its scan is a failure (history and
    /// `unresolved`, with that error), its cached figures stay, and only a
    /// later measurement or `ENOENT` resolves it.
    #[test]
    fn a_failed_lstat_keeps_the_unit_unresolved() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let fail = |_: &Path, _: &dyn Fn() -> bool| -> crate::Result<Usage> {
            Err(strata_types::StrataError::new(
                strata_types::Code::Unknown,
                "EIO",
            ))
        };
        let (ses, shadow) = ("sessions/s-aaaaaaaa", "sessions/.repos/s-aaaaaaaa");
        du.scan_unit(ses);
        du.scan_unit_using(ses, &AtomicBool::new(false), &fail);
        let figures = lock(&du.cache).units.get(ses).copied();
        assert!(figures.is_some());
        {
            let _locked = Locked::new(&root.join("sessions"));
            // A cancelled attempt records nothing.
            du.scan_unit_with(ses, &AtomicBool::new(true));
            assert_eq!(du.scan_json()["failed"].as_array().unwrap().len(), 1);
            du.scan_unit(ses);
            du.scan_unit(shadow);
        }
        let scan = du.scan_json();
        assert_eq!(units_of(&scan["unresolved"]), [shadow, ses], "{scan}");
        for u in scan["unresolved"].as_array().unwrap() {
            let error = u["error"].as_str().unwrap();
            assert!(error.contains("Permission denied"), "{error}");
        }
        assert_eq!(scan["failed"].as_array().unwrap().len(), 3, "{scan}");
        assert_eq!(du.counts()["unresolved_n"], 2);
        assert_eq!(lock(&du.cache).units.get(ses).copied(), figures);
        // Readable again: measured, resolved.
        du.scan_unit(ses);
        assert_eq!(units_of(&du.scan_json()["unresolved"]), [shadow]);
        // ENOENT: gone.
        fs::remove_dir_all(root.join(shadow)).unwrap();
        du.scan_unit(shadow);
        assert!(units_of(&du.scan_json()["unresolved"]).is_empty());
        assert_eq!(du.counts()["unresolved_n"], 0);
    }

    /// status-bar §11.4: a directory `report` cannot list hides its units
    /// without proving them gone, so their `unresolved` entries and cached
    /// figures stay. A listing that reads the directory, or finds it
    /// missing, drops them.
    #[test]
    fn an_unlistable_directory_keeps_its_units() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let fail = |_: &Path, _: &dyn Fn() -> bool| -> crate::Result<Usage> {
            Err(strata_types::StrataError::new(
                strata_types::Code::Unknown,
                "EIO",
            ))
        };
        let (ses, shadow) = ("sessions/s-aaaaaaaa", "sessions/.repos/s-aaaaaaaa");
        du.scan_unit(ses);
        du.scan_unit(shadow);
        du.scan_unit_using(ses, &AtomicBool::new(false), &fail);
        {
            let _locked = Locked::new(&root.join("sessions"));
            let listing = list_units(&root);
            assert_eq!(listing.unlisted, ["sessions/"]);
            assert!(
                listing
                    .units
                    .iter()
                    .all(|u| !u.key.starts_with("sessions/")),
                "{listing:?}"
            );
            du.report(false);
            assert!(du.wait_idle(Duration::from_secs(30)));
            assert_eq!(units_of(&du.scan_json()["unresolved"]), [ses]);
            let cache = lock(&du.cache);
            assert!(cache.units.contains_key(ses) && cache.units.contains_key(shadow));
        }
        assert!(list_units(&root).unlisted.is_empty());
        // Listed and missing: dropped.
        fs::remove_dir_all(root.join(ses)).unwrap();
        du.report(false);
        assert!(units_of(&du.scan_json()["unresolved"]).is_empty());
        assert!(!lock(&du.cache).units.contains_key(ses));
        assert!(du.wait_idle(Duration::from_secs(30)));
        // A missing directory lists nothing and proves its units gone.
        du.scan_unit_using(shadow, &AtomicBool::new(false), &fail);
        fs::remove_dir_all(root.join("sessions")).unwrap();
        assert!(list_units(&root).unlisted.is_empty());
        du.report(false);
        assert!(units_of(&du.scan_json()["unresolved"]).is_empty());
        assert!(!lock(&du.cache).units.contains_key(shadow));
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// status-bar §11.4: `counts` follows the scan state through an
    /// enqueue, a scan in flight, a hold that takes units off the queue and
    /// the workers' completion, and reads no lock.
    #[test]
    fn counts_mirror_the_scan_state() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let counts = |running: bool, active: u64, queued: u64, done: u64, full: bool| json!({ "running": running, "paused": false, "active": active, "queued": queued, "done": done, "measured_bytes": 0, "measured_files": 0, "full": full, "unresolved_n": 0 });
        assert_eq!(du.counts(), counts(false, 0, 0, 0, false));
        // No pass thread: the test runs the workers itself.
        du.scan_state().running = true;
        let keys = [
            "bases/app/t1",
            "store/tmp",
            "sessions/s-aaaaaaaa",
            "sessions/.repos/s-aaaaaaaa",
        ];
        du.enqueue(keys.iter().map(|k| (*k).to_owned()).collect(), true);
        assert_eq!(du.counts(), counts(true, 0, 4, 0, true));
        // `scan` locked elsewhere: `counts` still answers.
        {
            let _held = lock(&du.scan);
            assert_eq!(du.counts(), counts(true, 0, 4, 0, true));
        }
        du.scan_state()
            .active
            .insert("deps/app/s1".into(), Arc::new(AtomicBool::new(false)));
        assert_eq!(du.counts(), counts(true, 1, 4, 0, true));
        du.scan_state().active.remove("deps/app/s1");
        // A hold takes its session's units off the queue.
        let hold = du
            .hold_sessions(&["s-aaaaaaaa"], Duration::from_millis(10))
            .unwrap();
        assert_eq!(du.counts(), counts(true, 0, 2, 0, true));
        drop(hold);
        // The workers drain the queue; the pass ends.
        du.pass();
        let c = du.counts();
        assert_eq!(
            (c["running"].clone(), c["queued"].clone(), c["done"].clone()),
            (json!(false), json!(0), json!(2))
        );
        // The partial totals are the two measured units, and agree.
        assert!(c["measured_bytes"].as_u64().unwrap() > 0, "{c}");
        assert!(c["measured_files"].as_u64().unwrap() >= 2, "{c}");
        let j = du.scan_json();
        assert_eq!(j["active"], 0);
        assert_eq!(j["measured_bytes"], c["measured_bytes"]);
        assert_eq!(j["measured_files"], c["measured_files"]);
    }

    /// 0.3.8: a pass sizes what a person looks at first: sessions and
    /// checkouts, then the small store units and staging trees, then bases
    /// and deps, trash last; a never-measured unit before a stale one.
    #[test]
    fn the_queue_runs_sessions_and_checkouts_first_and_trash_last() {
        let rank = |k: &str, stale: bool| queue_rank(k, stale);
        let order = [
            "sessions/s-aaaaaaaa",
            "sessions/.repos/s-aaaaaaaa",
            "checkout/app",
            "store/tmp",
            "store/blobs/ab",
            "bases/app/.t9",
            "deps/app/.s9",
            "bases/app/t1",
            "deps/app/s1",
            "store/trash/1796387785694-9884ceb4f73e221abd6347533f3d6a3d",
            "store/trash-purge/1796387785694-9884ceb4f73e221abd6347533f3d6a3d",
        ];
        let ranks: Vec<u8> = order.iter().map(|k| rank(k, false)).collect();
        assert!(ranks.windows(2).all(|w| w[0] <= w[1]), "{ranks:?}");
        assert!(rank("bases/app/t1", false) < rank("sessions/s-aaaaaaaa", true) + 6);
        assert!(rank("sessions/s-aaaaaaaa", false) < rank("sessions/s-aaaaaaaa", true));
        assert!(rank("sessions/s-aaaaaaaa", true) < rank("store/tmp", false));
        assert!(rank("deps/app/s1", true) < rank("store/trash/1-2", false));
    }

    /// The queue a refresh builds follows that order: with the layout's units
    /// all missing, the first thing the pass takes is a session, the last a
    /// trash entry.
    #[test]
    fn a_refresh_queues_sessions_before_trash() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        // No pass thread (the test only reads the queue).
        du.scan_state().running = true;
        du.report(true);
        let st = du.scan_state();
        let keys: Vec<&String> = st.queue.iter().collect();
        let first = keys
            .iter()
            .position(|k| k.starts_with("sessions/"))
            .unwrap();
        let trash = keys
            .iter()
            .position(|k| k.starts_with("store/trash/"))
            .unwrap();
        let base = keys.iter().position(|k| k.starts_with("bases/")).unwrap();
        assert!(first < base && base < trash, "{keys:?}");
        assert_eq!(
            keys.iter().rposition(|k| k.starts_with("store/trash/")),
            Some(keys.len() - 1)
        );
    }

    #[test]
    fn report_and_scan_status_do_not_deadlock() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        let (tx, rx) = std::sync::mpsc::channel();
        let d2 = du.0.clone();
        std::thread::spawn(move || {
            std::thread::scope(|s| {
                let a = &d2;
                s.spawn(move || {
                    for _ in 0..300 {
                        a.report(true);
                    }
                });
                s.spawn(move || {
                    for _ in 0..20_000 {
                        let _ = a.scan_json();
                    }
                });
            });
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(60)).is_ok(),
            "report and scan_json deadlocked"
        );
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    #[test]
    fn cache_invalidation_on_change_new_and_rm() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let before = lock(&du.cache).units["bases/app/t1"];
        // a new generation under the tree moves the unit root's mtime
        std::thread::sleep(Duration::from_millis(20));
        file(&root.join("bases/app/t1/d2/g"), 500);
        let r = du.report(false);
        assert_eq!(r["bases"]["repos"]["app"]["stale"], 1, "{r}");
        assert_eq!(
            r["bases"]["repos"]["app"]["logical"], 3000,
            "stale figures are still shown"
        );
        assert!(du.wait_idle(Duration::from_secs(30)));
        let r = du.report(false);
        assert_eq!(r["bases"]["repos"]["app"]["logical"], 3500);
        assert_ne!(lock(&du.cache).units["bases/app/t1"], before);
        // a removed trash entry leaves the cache
        let gone = fs::read_dir(root.join("store/trash"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::remove_dir_all(&gone).unwrap();
        let r = du.report(false);
        assert_eq!(r["store"]["trash"]["entries"], 1);
        assert!(!lock(&du.cache).units.keys().any(|k| root.join(k) == gone));
        // new: sized at once, `new` record
        file(&root.join("sessions/s-bbbbbbbb/app/f"), 7000);
        du.on_new_timed("s-bbbbbbbb", Some(Duration::from_millis(1234)));
        assert!(du.wait_idle(Duration::from_secs(30)));
        let recs = du.records();
        let n = recs.iter().find(|r| r.session == "s-bbbbbbbb").unwrap();
        assert_eq!(n.event, "new");
        assert_eq!(n.fig.unwrap().logical, 7000);
        assert_eq!(n.create_ms, Some(1234));
        let r = du.report(false);
        let s = r["sessions"]["list"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session"] == "s-bbbbbbbb")
            .unwrap()
            .clone();
        assert_eq!(s["create_ms"], 1234);
        let cum = &r["savings"]["cumulative"];
        assert_eq!(
            (
                cum["timed"].clone(),
                cum["create_ms"].clone(),
                cum["timed_logical"].clone()
            ),
            (json!(1), json!(1234), json!(7000))
        );
        // a `seen` session has no time
        assert!(
            recs.iter()
                .filter(|r| r.event == "seen")
                .all(|r| r.create_ms.is_none())
        );
        // rm: `rm` record with the cached figures; entries dropped
        fs::remove_dir_all(root.join("sessions/s-bbbbbbbb")).unwrap();
        du.on_remove("s-bbbbbbbb", &[]);
        assert!(!lock(&du.cache).units.contains_key("sessions/s-bbbbbbbb"));
        let recs = du.records();
        let rm = recs.iter().rfind(|r| r.session == "s-bbbbbbbb").unwrap();
        assert_eq!((rm.event.as_str(), rm.fig.unwrap().logical), ("rm", 7000));
        let r = du.report(false);
        let cum = &r["savings"]["cumulative"];
        assert_eq!(cum["sessions"], 2);
        assert_eq!(cum["removed"], 1);
        assert_eq!(cum["before_since"], "unknown");
        // refresh re-sizes everything and records the full pass
        du.report(true);
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(lock(&du.cache).last_full.is_some());
        let r = du.report(false);
        assert!(r["scan"]["last_full"]["ended"].is_string());
    }

    fn lease_on(drain: &crate::drain::Drain) -> serde_json::Value {
        let on: crate::rpc::DrainParams = serde_json::from_value(json!({ "on": true })).unwrap();
        drain.command(&on, Vec::new, |_| true).unwrap().0["lease_id"].clone()
    }

    fn lease_off(drain: &crate::drain::Drain, id: &serde_json::Value) {
        let off: crate::rpc::DrainParams =
            serde_json::from_value(json!({ "on": false, "lease_id": id })).unwrap();
        drain.command(&off, Vec::new, |_| true).unwrap();
    }

    /// A lease stops the pass between units, leaves the keys queued and the
    /// full pass open; after the lease ends `resume_if_queued` finishes it.
    #[test]
    fn a_drain_stops_the_scan_between_units_and_resume_finishes_it() {
        let (_td, root) = tmp();
        layout(&root);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        let keys = [
            "sessions/s-aaaaaaaa",
            "sessions/.repos/s-aaaaaaaa",
            "bases/app/t1",
        ];
        {
            let mut st = du.scan_state();
            for k in keys {
                st.queued.insert(k.to_owned());
                st.queue.push_back(k.to_owned());
            }
            st.full_started = Some(now_ms());
            st.running = true;
        }
        let id = lease_on(&drain);
        du.pass();
        {
            let st = du.scan_state();
            assert!(!st.running);
            assert_eq!(st.queue.len(), 3, "nothing was scanned");
            assert_eq!(st.queued.len(), 3);
            assert!(st.full_started.is_some(), "the full pass stays open");
        }
        assert!(lock(&du.cache).last_full.is_none());
        assert!(lock(&du.cache).units.is_empty());
        // No lease, no resume until something is queued; a lease blocks it.
        du.resume_if_queued();
        assert!(!du.scan_state().running, "a lease keeps the scan down");
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(du.scan_state().queue.is_empty());
        assert!(lock(&du.cache).last_full.is_some());
        assert!(keys.iter().all(|k| lock(&du.cache).units.contains_key(*k)));
    }

    /// Codex r2 #7: a drain that lands as the last unit finishes, with a
    /// refresh pending, leaves that refresh queued as an open full sweep
    /// (never an idle scan with the refresh lost), and resume runs it.
    #[test]
    fn a_drain_at_sweep_end_keeps_the_pending_refresh_and_resume_runs_it() {
        let (_td, root) = tmp();
        layout(&root);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        {
            let mut st = du.scan_state();
            st.running = true;
            st.pass_closed = true;
            st.follow_up = Some(vec!["store/tmp".into(), "bases/app/t1".into()]);
        }
        let id = lease_on(&drain);
        du.pass();
        {
            let st = du.scan_state();
            assert!(!st.running);
            assert!(st.follow_up.is_none());
            assert_eq!(st.queue.len(), 2, "the refresh is queued, not dropped");
            assert!(
                st.full_started.is_some(),
                "and reported as an open full sweep"
            );
        }
        assert!(du.scan_json()["full"].as_bool().unwrap());
        // Codex r3 #7: the public reply says the sweep is still owed, and
        // paused, while the lease holds it back.
        for scan in [du.scan_json(), du.counts()] {
            assert_eq!(scan["running"], true, "{scan}");
            assert_eq!(scan["paused"], true, "{scan}");
            assert_eq!(scan["full"], true, "{scan}");
        }
        let row = du.progress_row().expect("a paused scan keeps its row");
        assert_eq!(row["paused"], true);
        assert_eq!(row["cancel"], "cancel");
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(lock(&du.cache).units.contains_key("store/tmp"));
        assert!(lock(&du.cache).last_full.is_some());
        for scan in [du.scan_json(), du.counts()] {
            assert_eq!(scan["running"], false, "{scan}");
            assert_eq!(scan["paused"], false, "{scan}");
        }
        assert!(du.progress_row().is_none());
    }

    /// Codex r3 #7: a refresh that arrives during a drain with no pass in
    /// flight is recorded (reported as owed and paused), not dropped, and
    /// runs after the drain; `last_full.started` is at or after the request.
    #[test]
    fn a_refresh_requested_during_a_drain_is_kept_and_runs_after_it() {
        let (_td, root) = tmp();
        layout(&root);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        let id = lease_on(&drain);
        let asked = now_ms();
        du.enqueue(vec!["store/tmp".into(), "bases/app/t1".into()], true);
        assert!(!du.scan_state().running, "the lease keeps the pass down");
        for scan in [du.scan_json(), du.counts()] {
            assert_eq!(scan["running"], true, "{scan}");
            assert_eq!(scan["paused"], true, "{scan}");
            assert_eq!(scan["full"], true, "{scan}");
        }
        assert_eq!(du.progress_row().expect("paused row")["paused"], true);
        du.resume_if_queued();
        assert!(!du.scan_state().running, "still held by the lease");
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(lock(&du.cache).units.contains_key("store/tmp"));
        assert!(lock(&du.cache).units.contains_key("bases/app/t1"));
        let last = lock(&du.cache).last_full.expect("the sweep ran");
        assert!(last.started_ms >= asked);
        assert_eq!(du.scan_json()["running"], false);
        assert_eq!(du.counts()["running"], false);
    }

    /// Codex l2r1 #10: a sweep that completes after `report` read its
    /// figures but before it read the scan state must not be reported
    /// complete with those older figures.
    #[test]
    fn a_sweep_ending_after_the_figures_are_read_is_not_reported_complete() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        {
            // A refresh's sweep runs (its pass thread is simulated).
            let mut st = du.scan_state();
            st.running = true;
            st.pass_closed = true;
            st.full_started = Some(now_ms());
        }
        let ending = Arc::clone(&*du);
        *lock(&du.after_figures) = Some(Box::new(move || {
            // The sweep measures `store/tmp` and ends, exactly as the pass
            // does: figures first, then `last_full` and `running`.
            ending.scan_unit("store/tmp");
            let mut st = ending.scan_state();
            ending.end_sweep(&mut st);
            st.running = false;
            st.pass_closed = false;
        }));
        let reply = du.report(false);
        assert_eq!(
            reply["store"]["tmp"]["pending"], 1,
            "these figures predate the sweep's measurement: {reply}"
        );
        assert_eq!(reply["scan"]["running"], true, "{}", reply["scan"]);
        assert_eq!(reply["scan"]["last_full"], Value::Null, "{}", reply["scan"]);
        // The next read reports the completion, with figures that include
        // the measurement (it may start a new pass for the other units).
        let next = du.report(false);
        assert_eq!(next["store"]["tmp"]["pending"], 0, "{next}");
        assert!(next["scan"]["last_full"].is_object(), "{}", next["scan"]);
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// Codex l2r1 (non-blocker): the first refresh on a fresh daemon that
    /// is already draining is paused before any pass started; its progress
    /// row counts from the request, not from 1970.
    #[test]
    fn a_paused_first_refresh_counts_its_elapsed_time_from_the_request() {
        let (_td, root) = tmp();
        layout(&root);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        let id = lease_on(&drain);
        du.enqueue(vec!["store/tmp".into()], true);
        let row = du.progress_row().expect("a paused row");
        assert_eq!(row["paused"], true);
        let elapsed = row["elapsed_ms"].as_u64().unwrap();
        assert!(elapsed < 60_000, "elapsed since the request: {elapsed} ms");
        let started = du.scan_json()["started"].clone();
        assert!(
            started.as_str().is_some_and(|at| !at.starts_with("1970")),
            "{started}"
        );
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// Codex du-speed r1 #1: the partial totals count from zero together with
    /// `done` whenever a new progress interval starts: a follow-up sweep, and
    /// a refresh owed behind a drain after an earlier pass left its totals.
    #[test]
    fn partial_totals_restart_with_each_progress_interval() {
        let (_td, root) = tmp();
        layout(&root);
        // A follow-up sweep starting where the previous one ended.
        let mut st = ScanState {
            done: 7,
            measured_bytes: 5_000_000,
            measured_files: 300,
            follow_up: Some(vec!["store/tmp".into()]),
            ..ScanState::default()
        };
        st.start_follow_up();
        assert_eq!((st.done, st.measured_bytes, st.measured_files), (0, 0, 0));
        // A refresh requested while a drain holds the scan back, after a
        // pass that left its totals behind.
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        {
            let mut st = du.scan_state();
            st.done = 4;
            st.measured_bytes = 9_000_000;
            st.measured_files = 40;
        }
        let id = lease_on(&drain);
        du.enqueue(vec!["store/tmp".into()], true);
        let c = du.counts();
        assert_eq!(c["paused"], true, "{c}");
        assert_eq!(
            (
                c["done"].clone(),
                c["measured_bytes"].clone(),
                c["measured_files"].clone()
            ),
            (json!(0), json!(0), json!(0)),
            "{c}"
        );
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        // The resumed sweep measured something, counted once.
        let c = du.counts();
        assert!(c["measured_files"].as_u64().unwrap() >= 1, "{c}");
    }

    /// The partial byte total is the private size: two cloned trees map the
    /// same blocks, so summing `allocated` would count them twice, while
    /// `private` counts what neither shares.
    #[test]
    fn partial_byte_total_is_the_private_size_not_allocated() {
        let (_td, root) = tmp();
        file(&root.join("bases/app/t1/f"), 4_000_000);
        strata_apfs::clone_tree(&root.join("bases/app/t1"), &root.join("bases/app/t2")).unwrap();
        let du = Du::open(&root);
        du.report(true);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let units = lock(&du.cache).units.clone();
        let a = &units["bases/app/t1"].fig;
        let b = &units["bases/app/t2"].fig;
        assert!(a.exact && b.exact, "{a:?} {b:?}");
        assert!(
            a.private + b.private < a.allocated + b.allocated,
            "{a:?} {b:?}"
        );
        let want: u64 = units.values().map(|e| e.fig.private).sum();
        let c = du.counts();
        assert_eq!(c["measured_bytes"], json!(want), "{c}");
        assert_eq!(du.scan_json()["measured_bytes"], json!(want));
    }

    /// A cancel drops a refresh that waits behind a drain: nothing is owed.
    #[test]
    fn a_cancel_drops_a_refresh_pending_behind_a_drain() {
        let (_td, root) = tmp();
        layout(&root);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        let id = lease_on(&drain);
        du.enqueue(vec!["store/tmp".into()], true);
        assert_eq!(du.counts()["running"], true);
        let reply = du.cancel_scan();
        assert_eq!(reply["cancelled"], false, "no pass was running");
        for scan in [du.scan_json(), du.counts()] {
            assert_eq!(scan["running"], false, "{scan}");
            assert_eq!(scan["paused"], false, "{scan}");
            assert_eq!(scan["full"], false, "{scan}");
        }
        assert!(du.progress_row().is_none());
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(lock(&du.cache).last_full.is_none(), "the refresh is gone");
    }

    /// A refresh pending alone (older state) is still resumed.
    #[test]
    fn resume_runs_a_pending_refresh_with_nothing_else_queued() {
        let (_td, root) = tmp();
        layout(&root);
        let du = Du::open(&root);
        du.scan_state().follow_up = Some(vec!["store/tmp".into()]);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(du.scan_state().follow_up.is_none());
        assert!(lock(&du.cache).units.contains_key("store/tmp"));
        assert!(lock(&du.cache).last_full.is_some());
    }

    /// A lease also stops the walk of one big unit: nothing is written or
    /// recorded as failed, and the caller is told to queue the unit again.
    /// 0.3.8: a pass sizes units on [`WORKERS`] (three) threads at the
    /// default disk and CPU priority, not utility, whatever priority the
    /// thread that kicked the pass had.
    #[test]
    fn pass_workers_run_three_wide_at_default_priority() {
        assert_eq!(WORKERS, 3);
        let (_td, root) = tmp();
        layout(&root);
        for n in 0..12 {
            file(&root.join(format!("sessions/s-w{n:07}/app/f")), 100);
        }
        let seen: Arc<Mutex<Vec<(i32, u32)>>> = Arc::default();
        let live = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let du = Du::open(&root);
        let (s2, l2, p2) = (seen.clone(), live.clone(), peak.clone());
        let walk: Arc<PassWalk> = Arc::new(move |p: &Path, stop: &dyn Fn() -> bool| {
            let io = unsafe { getiopolicy_np(0, 1) };
            let mut qos = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
            let mut rel = 0;
            unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &mut qos, &mut rel) };
            lock(&s2).push((io, qos as u32));
            let now = l2.fetch_add(1, Ordering::SeqCst) + 1;
            p2.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            l2.fetch_sub(1, Ordering::SeqCst);
            usage_with(p, stop)
        });
        *lock(&du.walk) = Some(walk);
        // The thread that kicks the pass is a utility one, as a background
        // request thread may be: the workers must not inherit it.
        std::thread::scope(|s| {
            s.spawn(|| {
                utility_io();
                du.report(true);
            });
        });
        assert!(du.wait_idle(Duration::from_secs(30)));
        let seen = lock(&seen);
        assert!(seen.len() >= 12, "{} walks", seen.len());
        assert!(
            seen.iter()
                .all(|(io, qos)| *io == 0 && *qos == libc::qos_class_t::QOS_CLASS_DEFAULT as u32),
            "{seen:?}"
        );
        let peak = peak.load(Ordering::SeqCst);
        assert!((2..=3).contains(&peak), "peak {peak} walks at once");
    }

    #[test]
    fn a_drain_stops_a_walk_in_progress_and_records_nothing() {
        let (_td, root) = tmp();
        layout(&root);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        let slow = |_: &Path, stop: &dyn Fn() -> bool| -> crate::Result<Usage> {
            let end = Instant::now() + Duration::from_secs(20);
            while !stop() {
                assert!(Instant::now() < end, "the walk was never asked to stop");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(strata_types::StrataError::new(
                strata_types::Code::Busy,
                "cancelled",
            ))
        };
        let key = "sessions/s-aaaaaaaa";
        let cancel = AtomicBool::new(false);
        let finished = std::thread::scope(|s| {
            let walk = s.spawn(|| du.scan_unit_inner(key, &cancel, true, &slow));
            std::thread::sleep(Duration::from_millis(60));
            lease_on(&drain);
            walk.join().unwrap()
        });
        assert!(!finished, "a yielded unit is not finished");
        assert!(lock(&du.cache).units.is_empty());
        let st = du.scan_state();
        assert!(st.failed.is_empty() && st.unresolved.is_empty());
    }

    #[test]
    fn a_reopened_du_reads_its_cache() {
        let (_td, root) = tmp();
        layout(&root);
        {
            let du = Du::open(&root);
            du.report(false);
            assert!(du.wait_idle(Duration::from_secs(30)));
            // wait_idle observes scan completion before the worker's final
            // save; this test needs a persisted cache before reopening.
            du.save();
        }
        let du = Du::open(&root);
        let r = du.report(false);
        assert_eq!(r["total"]["pending"], 0, "{r}");
    }
    /// `du.checkouts`: a configured repo gets a `projects.repos` entry even
    /// before it is measured, the figures arrive after a pass, and none of it
    /// enters `total`.
    #[test]
    fn checkouts_are_listed_unmeasured_then_measured_and_stay_out_of_total() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("app/src/main.rs"), 12_000);
        file(&outside.join("app/.git/HEAD"), 30);
        let du = Du::open(&root);
        du.set_checkouts(BTreeMap::from([
            ("app".to_owned(), outside.join("app")),
            ("gone".to_owned(), outside.join("gone")),
        ]));
        let first = du.report(false);
        let app = &first["projects"]["repos"]["app"];
        assert_eq!(app["path"], outside.join("app").to_string_lossy().as_ref());
        assert_eq!(
            (app["complete"].clone(), app["pending"].clone()),
            (json!(false), json!(1))
        );
        assert!(app["as_of"].is_null(), "{first}");
        assert_eq!(app["allocated"], 0);
        assert_eq!(
            first["projects"]["repos"]["gone"]["pending"], 1,
            "an unreadable path is listed too"
        );
        assert!(du.wait_idle(Duration::from_secs(30)));
        let second = du.report(false);
        let app = &second["projects"]["repos"]["app"];
        assert_eq!(app["complete"], true, "{second}");
        assert!(app["logical"].as_u64().unwrap() >= 12_030, "{app}");
        assert!(!app["as_of"].is_null());
        assert_eq!(second["projects"]["all"]["units"], 2);
        // Not in the data root's total, nor in its groups.
        assert_eq!(second["total"]["logical"], {
            let plain = Du::open(&root);
            plain.report(false);
            assert!(plain.wait_idle(Duration::from_secs(30)));
            plain.report(false)["total"]["logical"].clone()
        });
    }

    /// A repo that leaves the config or moves loses its cached figures; the
    /// reply keeps one entry per configured repo only.
    #[test]
    fn a_removed_or_moved_checkout_forgets_its_figures() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("a/f"), 9_000);
        file(&outside.join("b/f"), 9_000);
        let du = Du::open(&root);
        du.set_checkouts(BTreeMap::from([("app".to_owned(), outside.join("a"))]));
        du.report(false);
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(lock(&du.cache).units.contains_key("checkout/app"));
        du.set_checkouts(BTreeMap::from([("app".to_owned(), outside.join("b"))]));
        assert!(
            !lock(&du.cache).units.contains_key("checkout/app"),
            "a moved path starts over"
        );
        let r = du.report(false);
        assert_eq!(r["projects"]["repos"]["app"]["pending"], 1);
        assert!(du.wait_idle(Duration::from_secs(30)));
        du.set_checkouts(BTreeMap::new());
        let r = du.report(false);
        assert!(
            r["projects"]["repos"].as_object().unwrap().is_empty(),
            "{r}"
        );
        assert!(!lock(&du.cache).units.contains_key("checkout/app"));
    }

    /// A drain stops a checkout walk like any other unit's and leaves the
    /// unit queued for the resume.
    #[test]
    fn a_drain_stops_a_checkout_walk_and_resume_measures_it() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("app/f"), 9_000);
        let drain = crate::drain::Drain::default();
        let du = Du::open_guarded(&root, drain.clone());
        du.set_checkouts(BTreeMap::from([("app".to_owned(), outside.join("app"))]));
        {
            let mut st = du.scan_state();
            st.queued.insert("checkout/app".to_owned());
            st.queue.push_back("checkout/app".to_owned());
            st.running = true;
        }
        let id = lease_on(&drain);
        du.pass();
        assert!(!lock(&du.cache).units.contains_key("checkout/app"));
        assert_eq!(du.scan_state().queue.len(), 1);
        lease_off(&drain, &id);
        du.resume_if_queued();
        assert!(du.wait_idle(Duration::from_secs(30)));
        assert!(lock(&du.cache).units.contains_key("checkout/app"));
    }

    /// Codex l2r2 #10: a checkout whose root stats but whose walk always
    /// fails. The requested sweep counts it as done with an error
    /// (`unresolved`); successive ordinary polls do not restart it, so the
    /// documented completion test (`running` false, then `last_full.started`
    /// at or after the request) succeeds and stays true.
    #[test]
    fn a_persistently_unreadable_checkout_does_not_keep_a_refresh_running() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("app/f"), 9_000);
        let du = Du::open(&root);
        du.set_checkouts(BTreeMap::from([("app".to_owned(), outside.join("app"))]));
        let _locked = Locked::new(&outside.join("app"));
        let requested = now_ms();
        du.report(true);
        let mut finished = None;
        for _ in 0..200 {
            let r = du.report(false);
            let scan = &r["scan"];
            if scan["running"] == false
                && scan["last_full"]["started"]
                    .as_str()
                    .and_then(|at| strata_types::serde_rfc3339::parse(at).ok())
                    .is_some_and(|at| {
                        at.duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as u64
                            >= requested / 1000 * 1000
                    })
            {
                finished = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let r = finished.expect("the refresh's sweep never read as complete");
        assert_eq!(
            units_of(&r["scan"]["unresolved"]),
            ["checkout/app"],
            "{}",
            r["scan"]
        );
        for _ in 0..3 {
            let again = du.report(false);
            assert_eq!(again["scan"]["running"], false, "{}", again["scan"]);
        }
    }

    /// Codex l2r3 #6: a configured checkout whose walk succeeds but takes
    /// longer than [`MUTABLE_TTL`] (12 minutes here, on a skewed clock).
    /// After the refresh's sweep ends, a poll reports the completion; an
    /// ordinary poll never keeps `scan.running` true by queueing the next
    /// partial pass before it answers.
    #[test]
    fn a_slow_successful_checkout_does_not_keep_a_refresh_running() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("app/f"), 9_000);
        let du = Du::open(&root);
        du.set_checkouts(BTreeMap::from([("app".to_owned(), outside.join("app"))]));
        let skewed = du.skew_ms.clone();
        let walk: Arc<PassWalk> = Arc::new(move |p: &Path, stop: &dyn Fn() -> bool| {
            let measured = usage_with(p, stop);
            if p.ends_with("app") {
                std::thread::sleep(Duration::from_millis(150));
                skewed.fetch_add(12 * 60 * 1000, Ordering::SeqCst);
            }
            measured
        });
        *lock(&du.walk) = Some(walk);
        let requested = now_ms();
        du.report(true);
        let mut finished = None;
        for _ in 0..400 {
            let r = du.report(false);
            let scan = &r["scan"];
            if scan["running"] == false
                && scan["last_full"]["started"]
                    .as_str()
                    .and_then(|at| strata_types::serde_rfc3339::parse(at).ok())
                    .is_some_and(|at| {
                        at.duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as u64
                            >= requested / 1000 * 1000
                    })
            {
                finished = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let r = finished.expect("the refresh's sweep never read as complete");
        assert_eq!(r["scan"]["unresolved"], json!([]), "{}", r["scan"]);
        assert!(lock(&du.cache).units.contains_key("checkout/app"));
    }

    /// Codex l3r1 #7: two checkouts whose concurrent walks take 11m55s and
    /// 23m55s (skewed clock). When the refresh's sweep ends the first is
    /// already past [`MUTABLE_TTL`]; a desktop poll that queued it before
    /// each CLI poll kept the CLI seeing `running:true` pass after pass.
    /// After a sweep, ordinary reads re-queue no stale unit for
    /// [`SWEEP_IDLE`], so a client that polls for `running:false` (the
    /// shipped 0.3.6 contract) sees it; past the window they do again.
    #[test]
    fn two_staggered_slow_checkouts_leave_a_refresh_an_idle_window() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("alpha/f"), 9_000);
        file(&outside.join("beta/f"), 9_000);
        let du = Du::open(&root);
        du.set_checkouts(BTreeMap::from([
            ("alpha".to_owned(), outside.join("alpha")),
            ("beta".to_owned(), outside.join("beta")),
        ]));
        let skewed = du.skew_ms.clone();
        let walk: Arc<PassWalk> = Arc::new(move |p: &Path, stop: &dyn Fn() -> bool| {
            let measured = usage_with(p, stop);
            let (real, took) = if p.ends_with("alpha") {
                (80, (11 * 60 + 55) * 1000)
            } else if p.ends_with("beta") {
                (200, (23 * 60 + 55) * 1000)
            } else {
                return measured;
            };
            let from = skewed.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(real));
            skewed.fetch_max(from + took, Ordering::SeqCst);
            measured
        });
        *lock(&du.walk) = Some(walk);
        let requested = now_ms();
        let complete = |scan: &Value| {
            scan["running"] == false
                && scan["last_full"]["started"]
                    .as_str()
                    .and_then(|at| strata_types::serde_rfc3339::parse(at).ok())
                    .is_some_and(|at| {
                        at.duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as u64
                            >= requested / 1000 * 1000
                    })
        };
        du.report(true);
        let mut seen = None;
        for _ in 0..300 {
            // The desktop's minute poll, then the CLI's half-minute poll.
            du.report(false);
            let cli = du.report(false);
            if complete(&cli["scan"]) {
                seen = Some(cli);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let cli = seen.expect("the polling CLI never saw the sweep complete");
        // A checkout is past its TTL (alpha when the walks overlap, beta
        // when the pool ran them one after the other), yet nothing runs.
        assert!(
            cli["projects"]["all"]["stale"].as_u64() >= Some(1),
            "{}",
            cli["projects"]
        );
        // The window holds for every reader while it lasts.
        for _ in 0..3 {
            du.report(false);
            let again = du.report(false);
            assert!(complete(&again["scan"]), "{}", again["scan"]);
        }
        // Past it, stale units are measured again.
        du.skew_ms
            .fetch_add(SWEEP_IDLE.as_millis() as u64 + 1, Ordering::SeqCst);
        du.report(false);
        let after = du.report(false);
        assert_eq!(after["scan"]["running"], true, "{}", after["scan"]);
        assert!(du.wait_idle(Duration::from_secs(30)));
    }

    /// Codex l3r2 #5: a desktop poll selects a checkout already past its
    /// TTL while the full sweep runs; the sweep ends before that poll
    /// queues it. Queue insertion rechecks the idle window, so the stale
    /// checkout is not walked again inside [`SWEEP_IDLE`] and the next CLI
    /// poll sees `running:false`, while a never-measured unit selected by
    /// the same poll is still admitted and measured.
    #[test]
    fn a_stale_unit_selected_before_a_sweep_ends_is_not_queued_in_its_idle_window() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("alpha/f"), 9_000);
        file(&outside.join("beta/f"), 9_000);
        let du = Du::open(&root);
        let alpha = checkout_key("alpha");
        let beta = checkout_key("beta");
        du.set_checkouts(BTreeMap::from([(
            "alpha".to_owned(),
            outside.join("alpha"),
        )]));
        du.report(true);
        assert!(du.wait_idle(Duration::from_secs(30)));
        let measured = |key: &str| lock(&du.cache).units.get(key).map(|e| e.as_of_ms);
        let first = measured(&alpha).expect("the refresh measured alpha");
        // Past the refresh's idle window and alpha's TTL.
        du.skew_ms.fetch_add(
            (MUTABLE_TTL + SWEEP_IDLE).as_millis() as u64 + 1,
            Ordering::SeqCst,
        );
        for with_beta in [false, true] {
            if with_beta {
                du.set_checkouts(BTreeMap::from([
                    ("alpha".to_owned(), outside.join("alpha")),
                    ("beta".to_owned(), outside.join("beta")),
                ]));
                // The idle window of the previous round's sweep is over.
                du.skew_ms
                    .fetch_add(SWEEP_IDLE.as_millis() as u64 + 1, Ordering::SeqCst);
            }
            {
                // A refresh's sweep runs (its pass thread is simulated).
                let mut st = du.scan_state();
                st.running = true;
                st.pass_closed = true;
                st.full_started = Some(now_ms());
            }
            let ending = Arc::clone(&*du);
            *lock(&du.after_figures) = Some(Box::new(move || {
                let mut st = ending.scan_state();
                ending.end_sweep(&mut st);
                st.running = false;
                st.pass_closed = false;
            }));
            let desktop = du.report(false);
            assert_eq!(
                desktop["projects"]["all"]["stale"], 1,
                "alpha was selected as stale: {}",
                desktop["projects"]
            );
            if with_beta {
                assert!(du.wait_idle(Duration::from_secs(30)));
                assert!(measured(&beta).is_some(), "beta is admitted and measured");
            }
            let cli = du.report(false);
            assert_eq!(cli["scan"]["running"], false, "{}", cli["scan"]);
            assert!(cli["scan"]["last_full"].is_object(), "{}", cli["scan"]);
            assert!(du.wait_idle(Duration::from_secs(30)));
            assert_eq!(measured(&alpha), Some(first), "alpha was not walked again");
        }
    }

    /// Codex l3r3 #7: a plain poll selects two never-measured checkouts;
    /// before it queues them, the running sweep measures one and ends,
    /// opening its idle window. That checkout is not walked again; the one
    /// still unmeasured is.
    #[test]
    fn a_pending_checkout_measured_before_insertion_is_walked_once() {
        let (_td, root) = tmp();
        layout(&root);
        let (_pd, outside) = tmp();
        file(&outside.join("alpha/f"), 9_000);
        file(&outside.join("gamma/f"), 9_000);
        let du = Du::open(&root);
        du.set_checkouts(BTreeMap::from([
            ("alpha".to_owned(), outside.join("alpha")),
            ("gamma".to_owned(), outside.join("gamma")),
        ]));
        let walks: Arc<Mutex<HashMap<String, u32>>> = Arc::default();
        let counted = Arc::clone(&walks);
        let walk: Arc<PassWalk> = Arc::new(move |p: &Path, stop: &dyn Fn() -> bool| {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                *lock(&counted).entry(name.to_owned()).or_default() += 1;
            }
            usage_with(p, stop)
        });
        *lock(&du.walk) = Some(walk);
        {
            // A refresh's sweep runs (its pass thread is simulated).
            let mut st = du.scan_state();
            st.running = true;
            st.pass_closed = true;
            st.full_started = Some(now_ms());
        }
        let ending = Arc::clone(&*du);
        let alpha = checkout_key("alpha");
        *lock(&du.after_figures) = Some(Box::new(move || {
            // The sweep measures alpha, then ends: figures, then the state.
            assert!(ending.pass_walk(&alpha, &AtomicBool::new(false)));
            let mut st = ending.scan_state();
            ending.end_sweep(&mut st);
            st.running = false;
            st.pass_closed = false;
        }));
        let reply = du.report(false);
        assert_eq!(
            reply["projects"]["all"]["pending"], 2,
            "both were selected unmeasured: {}",
            reply["projects"]
        );
        assert!(du.wait_idle(Duration::from_secs(30)));
        let walks = lock(&walks).clone();
        assert_eq!(walks.get("alpha"), Some(&1), "{walks:?}");
        assert_eq!(walks.get("gamma"), Some(&1), "{walks:?}");
    }
}
