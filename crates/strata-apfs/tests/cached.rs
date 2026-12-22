//! apfs.md §5.11: `cached_size`.

mod common;

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use common::*;
use strata_apfs::{Attrs, attrs_of, cached_size};
use strata_types::RepoPath;

const MIB: u64 = 1 << 20;
const SIZE: u64 = 8 * MIB;

fn cached(p: &Path) -> u64 {
    cached_size(&File::open(p).unwrap()).unwrap()
}

/// Drop the file's pages from the page cache.
fn evict(p: &Path) {
    let f = File::open(p).unwrap();
    f.sync_all().unwrap();
    let len = f.metadata().unwrap().len() as usize;
    let (prot, flags) = (libc::PROT_READ, libc::MAP_SHARED);
    // SAFETY: a mapping of its own that nothing reads or writes.
    unsafe {
        let at = libc::mmap(std::ptr::null_mut(), len, prot, flags, f.as_raw_fd(), 0);
        assert_ne!(at, libc::MAP_FAILED);
        assert_eq!(libc::msync(at, len, libc::MS_INVALIDATE), 0);
        libc::munmap(at, len);
    }
}

fn attrs(root: &Path, name: &str) -> Attrs {
    attrs_of(root, &RepoPath::try_from(name.to_owned()).unwrap()).unwrap()
}

#[test]
fn it_counts_what_a_read_gets_without_the_disk() {
    let t = Tmp::new();
    let p = t.path.join("f");
    fs::write(&p, vec![7; SIZE as usize]).unwrap();
    assert_eq!(cached(&p), SIZE, "just written");
    evict(&p);
    assert_eq!(cached(&p), 0, "only on disk");

    // Reading brings pages in, and the kernel may read ahead.
    let f = File::open(&p).unwrap();
    f.read_exact_at(&mut vec![0; 2 * MIB as usize], 0).unwrap();
    let part = cached(&p);
    assert!((2 * MIB..SIZE).contains(&part), "{part}");
    drop(fs::read(&p).unwrap());
    assert_eq!(cached(&p), SIZE);

    // A write in place of a file on disk brings in the pages it changes.
    evict(&p);
    let w = OpenOptions::new().write(true).open(&p).unwrap();
    w.write_all_at(b"changed", SIZE / 2).unwrap();
    let part = cached(&p);
    assert!((1..MIB).contains(&part), "{part}");
}

#[test]
fn it_counts_to_the_end_of_the_file() {
    let t = Tmp::new();
    let p = t.path.join("f");
    // Nothing, less than a page, and more pages than one call asks about.
    for size in [0, 5, 65 * MIB + 5] {
        fs::write(&p, vec![7; size as usize]).unwrap();
        assert_eq!(cached(&p), size);
    }
    // Holes nobody has read are not in memory.
    let hole = t.path.join("hole");
    File::create(&hole).unwrap().set_len(SIZE).unwrap();
    assert_eq!(cached(&hole), 0);
}

/// The scan tells a write by the gen count and the times (§4.2 C), and the
/// question must not look like one.
#[test]
fn it_leaves_no_trace_of_a_write() {
    let t = Tmp::new();
    let p = t.path.join("f");
    fs::write(&p, vec![7; SIZE as usize]).unwrap();
    for evicted in [false, true] {
        if evicted {
            evict(&p);
        }
        let before = attrs(&t.path, "f");
        assert!(before.gen_count_known());
        cached(&p);
        let after = attrs(&t.path, "f");
        assert!(after.unchanged_since(&before), "{before:?} {after:?}");
        assert_eq!(after, before);
    }
}

#[test]
fn a_file_cut_short_or_removed_meanwhile_is_no_fault() {
    let t = Tmp::new();
    let p = t.path.join("f");
    fs::write(&p, vec![7; SIZE as usize]).unwrap();
    let f = File::open(&p).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(MIB)
        .unwrap();
    assert!(cached_size(&f).unwrap() <= MIB);
    fs::remove_file(&p).unwrap();
    assert_eq!(f.metadata().unwrap().nlink(), 0);
    assert!(cached_size(&f).unwrap() <= MIB);
    // What cannot be mapped is an error, not "nothing in memory".
    assert!(cached_size(&File::open(&t.path).unwrap()).is_err());
}
