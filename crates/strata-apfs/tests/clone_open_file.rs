//! apfs.md §5.4: `clone_open_file`.

mod common;

use std::fs::{self, File};
use std::path::Path;

use common::*;
use strata_apfs::clone_open_file;
use strata_types::Code;

#[test]
fn it_clones_the_file_that_was_opened() {
    let t = Tmp::new();
    let store = Tmp::new();
    let p = t.path.join("f");
    fs::write(&p, "OPENED").unwrap();
    let f = File::open(&p).unwrap();
    // Another file has its name by the time it is cloned, then none has.
    fs::write(t.path.join("g"), "OTHER").unwrap();
    fs::rename(t.path.join("g"), &p).unwrap();
    clone_open_file(&f, &p, &store.path.join("a")).unwrap();
    fs::remove_file(&p).unwrap();
    clone_open_file(&f, &p, &store.path.join("b")).unwrap();
    for name in ["a", "b"] {
        let got = fs::read(store.path.join(name)).unwrap();
        assert_eq!(got, b"OPENED", "{name}");
    }
}

/// As `clone_from_rooted` refuses them. The message names the path given.
#[test]
fn it_refuses_what_is_no_file_and_where_it_cannot_write() {
    let t = Tmp::new();
    let store = Tmp::new();
    let (p, dst) = (t.path.join("f"), store.path.join("x"));
    fs::write(&p, "OPENED").unwrap();
    let f = File::open(&p).unwrap();

    let dir = File::open(&t.path).unwrap();
    let e = assert_code(clone_open_file(&dir, &t.path, &dst), Code::IsDirectory);
    assert_eq!(e.detail.unwrap()["path"], t.path.to_str().unwrap());
    let null = Path::new("/dev/null");
    let r = clone_open_file(&File::open(null).unwrap(), null, &dst);
    assert_reason(r, Code::NotFile, "device");
    assert!(fs::symlink_metadata(&dst).is_err());

    let r = clone_open_file(&f, &p, &store.path.join("missing/x"));
    assert_code(r, Code::NoSuchPath);
    fs::write(&dst, "THERE").unwrap();
    let e = assert_code(clone_open_file(&f, &p, &dst), Code::Exists);
    assert_eq!(e.detail.unwrap()["dst_exists"], true);
    assert_eq!(fs::read(&dst).unwrap(), b"THERE");
}
