//! store.md §5.3: `put_open_file`, and a put of which nobody can say whether it
//! is durable.

mod support;

use std::fs::{self, File};

use strata_store::Seam;
use strata_types::Code;
use support::*;

fn files(env: &Env, dir: &str) -> usize {
    let found = snapshot(&env.store_dir().join(dir));
    let is_file = |s: &&Snap| matches!(s, Snap::File(_));
    found.values().filter(is_file).count()
}

#[test]
fn it_stores_the_file_that_was_opened() {
    let env = env();
    let s = env.open();
    let w = &env.checkout;
    let p = w.join("f");
    fs::write(&p, b"opened").unwrap();
    let f = File::open(&p).unwrap();
    // Another file has its name by the time it is stored.
    fs::write(w.join("g"), b"other").unwrap();
    fs::rename(w.join("g"), &p).unwrap();
    let id = s.put_open_file(&f, &p).unwrap();
    assert_eq!(s.read_blob(&id, 100).unwrap(), b"opened");
    // The rules of every put: one file per content, and no temp file is left.
    assert_eq!(s.put_bytes(b"opened").unwrap(), id);
    let e = s.put_open_file(&File::open(w).unwrap(), w).unwrap_err();
    assert_code(&e, Code::IsDirectory);
    assert_eq!((files(&env, "blobs"), files(&env, "tmp")), (1, 0));
}

#[test]
fn a_put_whose_directory_barrier_fails_is_uncertain() {
    let env = env();
    let s = env.open();
    let p = env.checkout.join("src");
    fs::write(&p, b"maybe there").unwrap();
    s.arm(Seam::DirBarrierFails { errno: libc::EIO });
    let e = s.put_blob(&p).unwrap_err();
    assert_code(&e, Code::Unknown);
    assert_eq!(e.detail.unwrap()["outcome"], "uncertain");
    // The rename was done. A later put finds the blob and reports success.
    assert_eq!((files(&env, "blobs"), files(&env, "tmp")), (1, 0));
    let id = s.put_blob(&p).unwrap();
    assert_eq!(s.read_blob(&id, 100).unwrap(), b"maybe there");
}
