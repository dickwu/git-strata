//! A checkpoint's scan puts a large entry that is only on disk into the store
//! as it reads it, so its content is read and hashed once (overlay.md "Large
//! files").

mod common;

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use common::*;
use strata_apfs::WatchEvent;
use strata_overlay::{
    Checkpointed, DEFAULT_DIRTY_CAPACITY, Overlay, OverlayFault, Tracker, checkpoint, compute,
    inject_fault, reconcile_full, release_fault, wait_fault,
};
use strata_store::Seam;
use strata_types::stage::{self, Stage, StageTimes};
use strata_types::{BlobId, CheckpointReason, Code, EntryKind, StrataError};

/// What counts as large in these tests, and what does without them.
const LARGE: usize = 16 << 20;
const LIMIT: u64 = 128 << 20;
/// Not in the base, and in it.
const NEW: &str = "big.bin";
const BASE: &str = "base.bin";

fn content(n: u8, len: usize) -> Vec<u8> {
    vec![n; len]
}

/// A world with a large file in the base, and a tracker that has seen it all.
fn world() -> (World, Tracker) {
    let w = World::with(|main| {
        default_tree(main);
        put(main, BASE, &content(0, LARGE));
    });
    let bytes = LARGE as u64;
    inject_fault(&w.ws, OverlayFault::LargeFrom { bytes });
    let mut t = Tracker::new(&w.ws, DEFAULT_DIRTY_CAPACITY);
    take(&w, &mut t, &[]).unwrap();
    (w, t)
}

fn edit(p: &Path, n: u8) {
    let f = OpenOptions::new().write(true).open(p).unwrap();
    f.write_all_at(&[n; 4096], (LARGE / 2) as u64).unwrap();
}

/// The next tool call's checkpoint after `changed`, as they are in memory.
fn take(w: &World, t: &mut Tracker, changed: &[&str]) -> Result<Checkpointed, StrataError> {
    static CALL: AtomicU64 = AtomicU64::new(0);
    let paths = changed.iter().map(|p| w.ws.join(p)).collect();
    t.inbox().note(&WatchEvent::Changed(paths));
    let id = format!("call-{}", CALL.fetch_add(1, Ordering::Relaxed));
    checkpoint(
        &w.ws_ref(),
        &w.base,
        Some(t),
        CheckpointReason::ToolCall { id },
    )
}

/// The same with `changed` only on disk, like files nobody used lately.
fn take_unused(w: &World, t: &mut Tracker, changed: &[&str]) -> Result<Checkpointed, StrataError> {
    changed.iter().for_each(|p| evict(&w.ws.join(p)));
    take(w, t, changed)
}

/// What a checkpoint found, which must be what a scan from nothing finds, with
/// how often it hashed and how many files it cloned into the store.
fn counted(
    w: &World,
    checkpoint: impl FnOnce() -> Result<Checkpointed, StrataError>,
) -> (Checkpointed, [u64; 2]) {
    let times = Arc::new(StageTimes::default());
    let scope = stage::enter(Some(times.clone()));
    let out = checkpoint().unwrap();
    drop(scope);
    let overlay = Overlay::from_checkpoint(&out.checkpoint);
    overlay.validate().unwrap();
    assert_eq!(overlay, reconcile_full(&w.ws_ref(), &w.base).unwrap());
    let counts = [Stage::Hash, Stage::Clone].map(|s| times.get(s).count);
    (out, counts)
}

fn blob(out: &Checkpointed, path: &str) -> Option<BlobId> {
    let entry = out
        .checkpoint
        .entries
        .iter()
        .find(|e| e.path.as_str() == path)?;
    match &entry.kind {
        EntryKind::Added { blob }
        | EntryKind::Modified { blob }
        | EntryKind::Renamed { blob, .. }
        | EntryKind::Untracked { blob } => Some(blob.clone()),
        EntryKind::Deleted => None,
    }
}

/// The store has the entry's content, and it is the file's.
fn assert_stored(w: &World, out: &Checkpointed, path: &str) {
    let id = blob(out, path).unwrap();
    assert!(
        w.store.read_blob(&id, 1 << 30).unwrap() == w.read(path),
        "{path}"
    );
}

fn blob_files(w: &World) -> BTreeSet<PathBuf> {
    let blobs = w.root.join("store/blobs");
    let files = w.store_files().into_iter();
    files.filter(|p| p.starts_with(&blobs)).collect()
}

#[test]
fn a_large_change_on_disk_is_hashed_once() {
    let (w, mut t) = world();
    let (new, base) = (w.ws.join(NEW), w.ws.join(BASE));
    let renamed_over = |p: &Path, n| {
        let temp = p.with_extension("tmp");
        fs::write(&temp, content(n, LARGE)).unwrap();
        fs::rename(&temp, p).unwrap();
    };
    let changes: [(&str, &str, &dyn Fn()); 7] = [
        ("a new file", NEW, &|| w.write(NEW, &content(1, LARGE))),
        ("written in place", NEW, &|| edit(&new, 2)),
        ("renamed over", NEW, &|| renamed_over(&new, 3)),
        ("another size", NEW, &|| {
            w.write(NEW, &content(4, LARGE + 1))
        }),
        ("the base's file in place", BASE, &|| edit(&base, 5)),
        ("the base's file renamed over", BASE, &|| {
            renamed_over(&base, 6)
        }),
        ("the base's file with another size", BASE, &|| {
            w.write(BASE, &content(7, LARGE + 1))
        }),
    ];
    for (what, path, change) in changes {
        change();
        let (out, counts) = counted(&w, || take_unused(&w, &mut t, &[path]));
        assert_eq!(counts, [1, 1], "{what}");
        assert_stored(&w, &out, path);
    }
}

/// The paths of a tool call are scanned one by one, a full scan reads what it
/// found at once.
#[test]
fn a_full_scan_stores_every_large_change() {
    let (w, mut t) = world();
    let names = [NEW, BASE, "other.bin"];
    for (n, name) in names.iter().enumerate() {
        w.write(name, &content(1 + n as u8, LARGE + n));
        evict(&w.ws.join(name));
    }
    let publish = CheckpointReason::BeforePublish;
    let (out, counts) = counted(&w, || {
        checkpoint(&w.ws_ref(), &w.base, Some(&mut t), publish)
    });
    // The hash without a clone stands for all the small files.
    assert_eq!(counts, [4, 3]);
    for name in names {
        assert_stored(&w, &out, name);
    }
}

/// The scan's hash, then the put's.
#[test]
fn every_other_file_is_hashed_twice() {
    let (w, mut t) = world();
    w.write(NEW, &content(1, LARGE));
    let (out, counts) = counted(&w, || take(&w, &mut t, &[NEW]));
    assert_eq!(counts, [2, 1], "it is in memory");
    assert_stored(&w, &out, NEW);

    w.write("small.bin", &content(1, LARGE - 1));
    let (_, counts) = counted(&w, || take_unused(&w, &mut t, &["small.bin"]));
    assert_eq!(counts, [2, 1], "it is small");

    // Its gen count cannot be read, so no read of it is proof.
    w.write(NEW, &content(2, LARGE));
    let at = w.ws.join(NEW);
    let f = OpenOptions::new().read(true).write(true).open(at).unwrap();
    // SAFETY: nobody writes the file while it is mapped here.
    let map = unsafe { memmap2::MmapMut::map_mut(&f).unwrap() };
    let (out, counts) = counted(&w, || take_unused(&w, &mut t, &[NEW]));
    assert_eq!(counts, [2, 1], "it is mapped to be written");
    assert_stored(&w, &out, NEW);
    drop(map);
    take(&w, &mut t, &[NEW]).unwrap();

    // Without a tracker nothing says whether a file of the base's size changed.
    w.write("small.bin", &content(3, LARGE - 1));
    evict(&w.ws.join(BASE));
    let mut fresh = Tracker::new(&w.ws, DEFAULT_DIRTY_CAPACITY);
    let (_, counts) = counted(&w, || take(&w, &mut fresh, &[]));
    assert_eq!(counts, [2, 1], "only the entry is put, not the base's file");
}

#[test]
fn only_a_checkpoint_stores() {
    let (w, mut t) = world();
    w.write(NEW, &content(2, LARGE));
    let before = w.store_files();
    let event = WatchEvent::Changed(vec![w.ws.join(NEW)]);
    t.inbox().note(&event);
    evict(&w.ws.join(NEW));
    compute(&w.ws_ref(), &w.base, &mut t, None).unwrap();
    evict(&w.ws.join(NEW));
    reconcile_full(&w.ws_ref(), &w.base).unwrap();
    assert_eq!(w.store_files(), before);
    // The checkpoint after it takes the scan's word and stores the file.
    let (out, counts) = counted(&w, || take(&w, &mut t, &[]));
    assert_eq!(counts, [1, 1]);
    assert_stored(&w, &out, NEW);
}

/// Written again while it is read, once or every time: the checkpoint has one
/// whole version, and the last one as soon as the writes stop.
#[test]
fn a_file_written_while_it_is_read_is_read_again() {
    for writes in [1, 2] {
        let (w, mut t) = world();
        let ws = w.ws.clone();
        let pause = || inject_fault(&ws, OverlayFault::PauseAfterHash { path: rp(NEW) });
        w.write(NEW, &content(1, LARGE));
        evict(&ws.join(NEW));
        pause();
        let mut counts = [0; 2];
        let out = thread::scope(|s| {
            s.spawn(|| {
                for n in 0..writes {
                    wait_fault(&ws).unwrap();
                    if n + 1 < writes {
                        pause();
                    }
                    put(&ws, NEW, &content(2 + n, LARGE));
                    release_fault(&ws);
                }
            });
            let times = Arc::new(StageTimes::default());
            let _scope = stage::enter(Some(times.clone()));
            let out = take(&w, &mut t, &[NEW]).unwrap();
            counts = [Stage::Hash, Stage::Clone].map(|s| times.get(s).count);
            out
        });
        // Both reads of the scan, and both puts for what it could not settle:
        // the first finds other content than the scan.
        assert_eq!(counts, [2 * u64::from(writes); 2], "{writes}");
        assert!(out.warnings.is_empty(), "{writes}: {:?}", out.warnings);
        assert_stored(&w, &out, NEW);

        t.inbox().note(&WatchEvent::Changed(vec![ws.join(NEW)]));
        let (next, _) = counted(&w, || take(&w, &mut t, &[]));
        assert!(
            next.changed.is_empty(),
            "{writes}: nothing is left to settle"
        );
    }
}

/// Moved aside and back while the scan reads the file that has its name
/// meanwhile. Its attrs are the same before and after.
#[test]
fn a_file_moved_aside_and_back_keeps_its_own_content() {
    let (w, mut t) = world();
    let ws = w.ws.clone();
    let (at, aside) = (ws.join(NEW), w.tmp.join("aside.bin"));
    w.write(NEW, &content(1, LARGE));
    evict(&at);
    let before = blob_files(&w);
    inject_fault(&ws, OverlayFault::PauseBeforeRead { path: rp(NEW) });
    inject_fault(&ws, OverlayFault::PauseAfterHash { path: rp(NEW) });
    let swapped = || {
        thread::scope(|s| {
            s.spawn(|| {
                wait_fault(&ws).unwrap();
                fs::rename(&at, &aside).unwrap();
                fs::write(&at, content(2, LARGE)).unwrap();
                release_fault(&ws);
                wait_fault(&ws).unwrap();
                fs::rename(&aside, &at).unwrap();
                release_fault(&ws);
            });
            take(&w, &mut t, &[NEW])
        })
    };
    let (out, counts) = counted(&w, swapped);
    // The scan reads the other file without storing it, and then its own.
    assert_eq!(counts, [2, 1]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_stored(&w, &out, NEW);
    let new = blob_files(&w).difference(&before).count();
    assert_eq!(new, 1, "no copy of the other file");
}

/// Two large files have each other's names whenever the scan reads the second.
/// It finds the first one's content there, which the store has by then.
#[test]
fn a_blob_stored_for_one_path_says_nothing_about_another() {
    let (w, mut t) = world();
    let (first, second) = ("a.bin", "b.bin");
    w.write(first, &content(1, LARGE));
    w.write(second, &content(2, LARGE));
    let ws = w.ws.clone();
    let exchange = || {
        let (a, b, aside) = (ws.join(first), ws.join(second), w.tmp.join("aside.bin"));
        fs::rename(&a, &aside).unwrap();
        fs::rename(&b, &a).unwrap();
        fs::rename(&aside, &b).unwrap();
    };
    let pause = || {
        let path = rp(second);
        inject_fault(&ws, OverlayFault::PauseAfterHash { path });
    };
    inject_fault(&ws, OverlayFault::PauseBeforeRead { path: rp(second) });
    pause();
    let exchanged = || {
        thread::scope(|s| {
            s.spawn(|| {
                wait_fault(&ws).unwrap();
                exchange();
                release_fault(&ws);
                // Read once: a file that is not the one the scan looked at.
                wait_fault(&ws).unwrap();
                pause();
                release_fault(&ws);
                // Read again, the same file, which then has its old name back.
                wait_fault(&ws).unwrap();
                exchange();
                release_fault(&ws);
            });
            take_unused(&w, &mut t, &[first, second])
        })
    };
    let (out, counts) = counted(&w, exchanged);
    // One put for the first file. For the second a hash, a put, and both puts
    // for what the scan could not settle.
    assert_eq!(counts, [5, 4]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    assert_stored(&w, &out, first);
    assert_stored(&w, &out, second);
}

/// Gone, or a symlink out of the workspace, by the time it is read.
#[test]
fn a_file_replaced_before_it_is_read_is_not_followed() {
    let (w, mut t) = world();
    let ws = w.ws.clone();
    let outside = w.tmp.join("outside.bin");
    fs::write(&outside, content(9, LARGE)).unwrap();
    let link = || std::os::unix::fs::symlink(&outside, ws.join(NEW)).unwrap();
    for (what, replace) in [
        ("gone", None),
        ("a symlink", Some(&link as &(dyn Fn() + Sync))),
    ] {
        w.write(NEW, &content(1, LARGE));
        evict(&ws.join(NEW));
        let before = blob_files(&w);
        inject_fault(&ws, OverlayFault::PauseBeforeRead { path: rp(NEW) });
        let out = thread::scope(|s| {
            s.spawn(|| {
                wait_fault(&ws).unwrap();
                fs::remove_file(ws.join(NEW)).unwrap();
                if let Some(replace) = replace {
                    replace();
                }
                release_fault(&ws);
            });
            take(&w, &mut t, &[NEW]).unwrap()
        });
        let stored = blob(&out, NEW).map(|id| w.store.read_blob(&id, 1 << 30).unwrap());
        let target = outside.as_os_str().as_encoded_bytes().to_vec();
        assert_eq!(stored, replace.map(|_| target), "{what}");
        let overlay = Overlay::from_checkpoint(&out.checkpoint);
        let cold = reconcile_full(&w.ws_ref(), &w.base).unwrap();
        assert_eq!(overlay, cold, "{what}");
        let new = blob_files(&w).difference(&before).count();
        assert_eq!(
            new,
            replace.iter().count(),
            "{what}: no copy of a large file"
        );
        let _ = fs::remove_file(ws.join(NEW));
        take(&w, &mut t, &[NEW]).unwrap();
    }
}

/// A put the store refuses while the file is scanned costs the time saved and
/// a temp clone, which a gc removes. Refused again for the entry, it fails the
/// checkpoint as ever.
#[test]
fn a_refused_put_is_tried_again_for_the_entry() {
    let (w, mut t) = world();
    let refuse = || w.store.arm(Seam::BlobRenameFails { errno: libc::EIO });
    w.write(NEW, &content(1, LARGE));
    refuse();
    let (out, counts) = counted(&w, || take_unused(&w, &mut t, &[NEW]));
    assert_eq!(counts, [3, 2], "both puts, and the scan's own read");
    assert_stored(&w, &out, NEW);

    w.write(NEW, &content(2, LARGE));
    refuse();
    refuse();
    let e = take_unused(&w, &mut t, &[NEW]).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    assert_eq!(e.detail.unwrap()["outcome"], "not_written");
    evict(&w.ws.join(NEW));
    let (out, counts) = counted(&w, || take(&w, &mut t, &[]));
    assert_eq!(
        counts,
        [1, 1],
        "the change was kept for the next checkpoint"
    );
    assert_stored(&w, &out, NEW);
}

/// The blob may be there without being durable. A second put would find it and
/// call it stored, so the scan's is the last word.
#[test]
fn an_uncertain_put_fails_the_checkpoint() {
    let (w, mut t) = world();
    w.write(NEW, &content(1, LARGE));
    w.store.arm(Seam::DirBarrierFails { errno: libc::EIO });
    let e = take_unused(&w, &mut t, &[NEW]).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    assert_eq!(e.detail.unwrap()["outcome"], "uncertain");
    let recorded = w.store.latest_checkpoint(&w.sid, &w.repo).unwrap().unwrap();
    assert!(recorded.entries.is_empty(), "{recorded:?}");
    let (out, _) = counted(&w, || take(&w, &mut t, &[]));
    assert_stored(&w, &out, NEW);
}

/// A base file written to and then written back is no entry. Its blob belongs
/// to nothing, and the next gc past the age floor takes it.
#[test]
fn a_blob_no_entry_needs_goes_with_the_next_gc() {
    let (w, mut t) = world();
    let before = blob_files(&w);
    edit(&w.ws.join(BASE), 9);
    edit(&w.ws.join(BASE), 0);
    let (out, counts) = counted(&w, || take_unused(&w, &mut t, &[BASE]));
    assert_eq!((counts, out.changed.len()), ([1, 1], 0));
    assert_eq!(blob_files(&w).difference(&before).count(), 1);
    w.store.arm(Seam::AgeFloor { secs: 0 });
    w.store.gc(Duration::from_secs(3600)).unwrap();
    assert_eq!(blob_files(&w), before);

    // What one scan stored says nothing about the next checkpoint's blobs:
    // the same file, now an entry for its mode, is put again.
    fs::set_permissions(w.ws.join(BASE), Permissions::from_mode(0o755)).unwrap();
    let (out, counts) = counted(&w, || take(&w, &mut t, &[BASE]));
    assert_eq!(counts, [2, 1]);
    assert_stored(&w, &out, BASE);
}

/// Ends the other thread of a scope, also when this one fails.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn large_puts_and_gc_share_the_store() {
    let (w, mut t) = world();
    let names = ["a.bin", "b.bin", "c.bin"];
    let (store, stop) = (&w.store, &AtomicBool::new(false));
    thread::scope(|s| {
        let gc = s.spawn(move || {
            let mut runs = 0;
            while !stop.load(Ordering::SeqCst) {
                store.gc(Duration::from_secs(3600)).unwrap();
                runs += 1;
            }
            runs
        });
        let done = Stop(stop);
        for round in 0..3u8 {
            for (i, name) in names.iter().enumerate() {
                w.write(name, &content(1 + round * 3 + i as u8, LARGE));
            }
            let (out, counts) = counted(&w, || take_unused(&w, &mut t, &names));
            assert_eq!(counts, [3, 3]);
            for name in names {
                assert_stored(&w, &out, name);
            }
        }
        drop(done);
        assert!(gc.join().unwrap() > 0);
    });
}

/// Holes are not in memory before somebody reads them, and cost no disk.
#[test]
fn the_limit_without_these_tests() {
    let w = World::new();
    let mut t = Tracker::new(&w.ws, DEFAULT_DIRTY_CAPACITY);
    take(&w, &mut t, &[]).unwrap();
    for (size, hashes) in [(LIMIT - 1, 2), (LIMIT, 1)] {
        let f = File::create(w.ws.join(NEW)).unwrap();
        f.set_len(size).unwrap();
        let (out, counts) = counted(&w, || take(&w, &mut t, &[NEW]));
        assert_eq!(counts, [hashes, 1], "{size}");
        assert_stored(&w, &out, NEW);
    }
}
