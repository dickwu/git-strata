//! What the checkpoint after one change to a large file costs (overlay.md
//! "Large files").
//!
//! A benchmark, not a test: it only prints. Run it alone and optimized:
//!
//! ```sh
//! cargo test --release --locked -p strata-overlay --test large_files -- --ignored --nocapture
//! ```
//!
//! A checkpoint needs the hash of a changed file twice: for its scan, and for
//! the clone the store keeps. "apart" runs the scan first, so that each of the
//! two reads the file, as in every checkpoint before large files on disk were
//! stored by the scan; the checkpoint's own scan, which then finds the file in
//! the cache, is not counted. "as it is" is the checkpoint as it runs now.
//!
//! `LARGE_FILES_MIB=32,512` measures other sizes, and `LARGE_FILES_FROM_MIB=64`
//! shows what another limit for storing during the scan would do.

mod common;

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use strata_apfs::WatchEvent;
use strata_overlay::{
    Checkpointed, DEFAULT_DIRTY_CAPACITY, OverlayFault, Tracker, checkpoint, compute, inject_fault,
};
use strata_types::stage::{self, Stage, StageTimes};
use strata_types::{CheckpointReason, EntryKind};

const MIB: usize = 1 << 20;
const FILE: &str = "big.bin";

/// How the file changes: always the same 4 KiB in its middle.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Written in place; the rest of the file is in the page cache.
    InPlace,
    /// Written in place; the rest is only on disk, like a database nobody
    /// has read lately.
    InPlaceCold,
    /// A new file renamed over the old one, as editors save.
    Renamed,
    /// Truncated and written again from the start.
    Rewritten,
    None,
    /// Written again with the bytes it had, as a build does with its output.
    /// The latest checkpoint has the blob, so nothing is stored.
    Same,
}

fn change(p: &Path, how: Change, round: u8) {
    let len = fs::metadata(p).unwrap().len() as usize;
    let at = len / 2;
    let whole = || {
        let mut bytes = fs::read(p).unwrap();
        bytes[at..at + 4096].fill(round);
        bytes
    };
    match how {
        Change::InPlace | Change::InPlaceCold => {
            let f = OpenOptions::new().write(true).open(p).unwrap();
            f.write_all_at(&[round; 4096], at as u64).unwrap();
        }
        Change::Renamed => {
            let temp = p.with_extension("tmp");
            fs::write(&temp, whole()).unwrap();
            fs::rename(&temp, p).unwrap();
        }
        Change::Rewritten => fs::write(p, whole()).unwrap(),
        Change::Same => fs::write(p, fs::read(p).unwrap()).unwrap(),
        Change::None => {}
    }
}

/// CPU time and bytes read from disk by this process so far.
fn usage() -> (Duration, u64) {
    let mut cpu: libc::rusage = unsafe { std::mem::zeroed() };
    let mut io: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: both structs are of the kind the call writes.
    unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut cpu), 0);
        let out = (&raw mut io).cast();
        let got = libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V4, out);
        assert_eq!(got, 0);
    }
    let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    (
        time(cpu.ru_utime) + time(cpu.ru_stime),
        io.ri_diskio_bytesread,
    )
}

/// Bytes only this file holds: what deleting it would free.
fn private_size(p: &Path) -> u64 {
    #[repr(C, packed(4))]
    struct Reply {
        len: u32,
        private: u64,
    }
    let path = CString::new(p.as_os_str().as_bytes()).unwrap();
    let mut want: libc::attrlist = unsafe { std::mem::zeroed() };
    want.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    want.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE;
    let mut got = Reply { len: 0, private: 0 };
    // SAFETY: `got` is as large as said, and `path` ends in a NUL.
    let done = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut want).cast(),
            (&raw mut got).cast(),
            size_of::<Reply>(),
            libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
    got.private
}

#[derive(Clone, Default)]
struct Cost {
    wall: Duration,
    cpu: Duration,
    read: u64,
    /// How often the whole file was hashed.
    hashes: u64,
    clones: u64,
    clone: Duration,
    hash: Duration,
    /// Bytes only the previous checkpoint's blob holds now: the change took
    /// them out of the workspace.
    kept: u64,
}

struct Bench {
    w: World,
    t: Tracker,
    round: u8,
    /// The blob the last checkpoint stored.
    last: PathBuf,
}

impl Bench {
    fn new(size: usize) -> Bench {
        let w = World::new();
        // Not compressible, and no two chunks alike.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let bytes: Vec<u8> = (0..size / 8)
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed.to_le_bytes()
            })
            .collect();
        w.write(FILE, &bytes);
        if let Ok(from) = std::env::var("LARGE_FILES_FROM_MIB") {
            let bytes = from.parse::<u64>().unwrap() << 20;
            inject_fault(&w.ws, OverlayFault::LargeFrom { bytes });
        }
        let mut t = Tracker::new(&w.ws, DEFAULT_DIRTY_CAPACITY);
        let first = CheckpointReason::BeforePublish;
        let out = checkpoint(&w.ws_ref(), &w.base, Some(&mut t), first).unwrap();
        Bench {
            last: blob_file(&w, &out),
            w,
            t,
            round: 0,
        }
    }

    /// Change the file and take the next tool call's checkpoint; with `apart`
    /// after a scan of its own.
    fn checkpoint_after(&mut self, how: Change, apart: bool) -> Cost {
        self.round += 1;
        let p = self.w.ws.join(FILE);
        if how != Change::None {
            change(&p, how, self.round);
            self.t.inbox().note(&WatchEvent::Changed(vec![p.clone()]));
        }
        let kept = private_size(&self.last);
        match how {
            Change::InPlaceCold => evict(&p),
            _ => drop(fs::read(&p).unwrap()),
        }
        let times = Arc::new(StageTimes::default());
        let counted = stage::enter(Some(times.clone()));
        let reason = CheckpointReason::ToolCall {
            id: format!("{how:?}-{apart}-{}", self.round),
        };
        let (cpu, read) = usage();
        let start = Instant::now();
        if apart {
            compute(&self.w.ws_ref(), &self.w.base, &mut self.t, Some(&[])).unwrap();
        }
        let scanned = times.get(Stage::Scan).total;
        let out = checkpoint(&self.w.ws_ref(), &self.w.base, Some(&mut self.t), reason).unwrap();
        let mut wall = start.elapsed();
        if apart {
            wall -= times.get(Stage::Scan).total - scanned;
        }
        let (cpu_after, read_after) = usage();
        drop(counted);
        assert!(out.recorded && out.warnings.is_empty());
        self.last = blob_file(&self.w, &out);
        if !matches!(how, Change::None | Change::Same) {
            // The clone costs no space: every block is still the workspace's
            // too.
            assert_eq!(private_size(&self.last), 0);
        }
        let (clone, hash) = (times.get(Stage::Clone), times.get(Stage::Hash));
        Cost {
            wall,
            cpu: cpu_after - cpu,
            read: read_after - read,
            hashes: hash.count,
            clones: clone.count,
            clone: clone.total,
            hash: hash.total,
            kept,
        }
    }
}

/// Where the store keeps the large file's content in this checkpoint.
fn blob_file(w: &World, out: &Checkpointed) -> PathBuf {
    let mut entries = out.checkpoint.entries.iter();
    let entry = entries.find(|e| e.path.as_str() == FILE).unwrap();
    let EntryKind::Untracked { blob } = &entry.kind else {
        panic!("{entry:?}")
    };
    let blobs = w.root.join("store/blobs");
    blobs.join(&blob.as_str()[..2]).join(blob.as_str())
}

fn median<T: Copy + Ord>(costs: &[Cost], of: impl Fn(&Cost) -> T) -> T {
    let mut v: Vec<T> = costs.iter().map(of).collect();
    v.sort();
    v[v.len() / 2]
}

#[test]
#[ignore = "a benchmark of some minutes; run it alone and optimized"]
fn what_a_checkpoint_of_a_large_file_costs() {
    let sizes = std::env::var("LARGE_FILES_MIB").unwrap_or("16,64,128,256,1024".into());
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let mib = |n: u64| n as f64 / MIB as f64;
    println!(
        "| MiB | change | scan and store | wall ms (min-max) | CPU ms | hash ms | clone ms | \
         MiB hashed | MiB read | clones | only in the previous blob, MiB |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for size in sizes.split(',').map(|s| s.parse::<usize>().unwrap()) {
        let mut b = Bench::new(size * MIB);
        let rounds = if size > 512 { 3 } else { 5 };
        for how in [
            Change::InPlace,
            Change::InPlaceCold,
            Change::Renamed,
            Change::Rewritten,
            Change::None,
            Change::Same,
        ] {
            let mut costs = [Vec::new(), Vec::new()];
            // Turn about, so a busy moment on the machine hits both alike.
            for _ in 0..rounds {
                costs[0].push(b.checkpoint_after(how, true));
                costs[1].push(b.checkpoint_after(how, false));
            }
            for (name, c) in ["apart", "as it is"].iter().zip(&costs) {
                let wall = |c: &Cost| c.wall;
                let (lo, hi) = (
                    c.iter().map(wall).min().unwrap(),
                    c.iter().map(wall).max().unwrap(),
                );
                println!(
                    "| {size} | {how:?} | {name} | {:.0} ({:.0}-{:.0}) | {:.0} | {:.0} | {:.1} | {} | {:.0} | {} | {:.2} |",
                    ms(median(c, wall)),
                    ms(lo),
                    ms(hi),
                    ms(median(c, |c| c.cpu)),
                    ms(median(c, |c| c.hash)),
                    ms(median(c, |c| c.clone)),
                    median(c, |c| c.hashes) * size as u64,
                    mib(median(c, |c| c.read)),
                    median(c, |c| c.clones),
                    mib(median(c, |c| c.kept)),
                );
            }
        }
    }
}
