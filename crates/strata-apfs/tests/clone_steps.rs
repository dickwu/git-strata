//! apfs.md §5.4: `clone_tree_stoppable`.

mod common;

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use strata_apfs::seams::set_before_open;
use strata_apfs::{Result, clone_tree_rooted, clone_tree_stoppable, with_walk_stop};
use strata_types::Code;

/// More than a directory may hold before it is cloned entry by entry.
const PACKAGES: usize = 70;

struct Hook;

impl Hook {
    /// `see` gets every name on the way to a destination, from now until the
    /// hook is dropped.
    fn set(see: impl Fn(&OsStr) + 'static) -> Hook {
        set_before_open(Some(Box::new(move |_, name| see(name))));
        Hook
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        set_before_open(None);
    }
}

/// A base as a workspace gets it: sources, and dependencies that nobody may
/// write to, a part of them in a package store.
fn base(at: &Path) {
    let file = |path: String, text: &str| {
        fs::create_dir_all(at.join(&path).parent().unwrap()).unwrap();
        fs::write(at.join(&path), text).unwrap();
    };
    file("package.json".into(), "{}");
    file("run.sh".into(), "#!/bin/sh");
    file("src/deep/er/a.ts".into(), "a");
    for n in 0..PACKAGES {
        file(format!("node_modules/p{n}/lib/index.js"), "p");
        file(
            format!("node_modules/.bun/s{n}/node_modules/s{n}/index.js"),
            "s",
        );
        let link = at.join(format!("node_modules/link{n}"));
        symlink(format!(".bun/s{n}/node_modules/s{n}"), link).unwrap();
    }
    fs::create_dir(at.join("empty")).unwrap();
    symlink("nowhere", at.join("dangling")).unwrap();
    set_mode(&at.join("run.sh"), 0o755);
    set_mode(&at.join("package.json"), 0o444);
    for dir in ["node_modules/p7", "node_modules/.bun", "node_modules"] {
        set_mode(&at.join(dir), 0o555);
    }
    for file in ["package.json", "dangling", "node_modules/link3"] {
        set_mtime(&at.join(file), 1_000_000_000, 123_456_789);
    }
}

fn stoppable(src: &Path, root: &Path, dst: &str) -> Result<()> {
    with_walk_stop(Arc::default(), || clone_tree_stoppable(src, root, &rp(dst)))
}

/// The names that something was cloned or made under, in order.
fn landed(clone: impl FnOnce()) -> Vec<String> {
    let names = Rc::new(RefCell::new(Vec::new()));
    let seen = names.clone();
    let _hook = Hook::set(move |name| {
        let name = name.to_string_lossy().into_owned();
        seen.borrow_mut().push(name);
    });
    clone();
    names.take()
}

#[test]
fn it_makes_the_tree_that_one_call_makes() {
    let t = Tmp::new();
    let src = t.join("base");
    fs::create_dir(&src).unwrap();
    base(&src);
    let names = landed(|| stoppable(&src, &t.path, "steps").unwrap());
    let once = |name: &str| names.iter().any(|n| n == name);
    assert!(once("p0") && once("s0"), "each package by itself");
    assert!(!once("lib") && !once("deep"), "and whole");

    clone_tree_rooted(&src, &t.path, &rp("whole")).unwrap();
    assert_eq!(snapshot(&t.join("steps")), snapshot(&t.join("whole")));
    // Build tools go by the times of files. Either way the directories are new.
    let files = snapshot(&src).into_iter();
    for (path, _) in files.filter(|(_, what)| !what.starts_with('d')) {
        let of = |copy: &str| mtime_ns(&t.join(copy).join(&path));
        assert_eq!(of("steps"), of("base"), "{}", path.display());
        assert_eq!(of("whole"), of("base"), "{}", path.display());
    }
}

#[test]
fn it_stops_between_two_packages() {
    let t = Tmp::new();
    let src = t.join("base");
    fs::create_dir(&src).unwrap();
    base(&src);
    for (at, prefix) in [("node_modules", "p"), ("node_modules/.bun", "s")] {
        let (stop, seen) = (Arc::new(AtomicBool::new(false)), Rc::new(Cell::new(0)));
        let (raise, count) = (stop.clone(), seen.clone());
        let hook = Hook::set(move |name| {
            let name = name.to_string_lossy();
            let digits = name.strip_prefix(prefix).unwrap_or_default();
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                count.set(count.get() + 1);
                raise.fetch_or(count.get() == 5, Ordering::SeqCst);
            }
        });
        let dst = rp(&format!("to-{prefix}"));
        let clone = || clone_tree_stoppable(&src, &t.path, &dst);
        assert_reason(with_walk_stop(stop, clone), Code::Busy, "stopped");
        drop(hook);
        assert_eq!(seen.get(), 5, "{at}: none after the flag went up");
        let made = fs::read_dir(t.join(dst.as_str()).join(at)).unwrap();
        assert!(made.count() < PACKAGES, "{at}");
    }
}

/// An isolated `node_modules` has links in it, and all packages in one `.bun`.
/// So does that of each app in a workspace, too far down to be taken apart.
#[test]
fn the_packages_of_an_isolated_install_are_cloned_one_by_one() {
    let t = Tmp::new();
    let src = t.join("base");
    for (at, package) in [("node_modules", "s"), ("apps/web/node_modules", "w")] {
        for n in 0..PACKAGES {
            let name = format!("{package}{n}");
            let dir = format!(".bun/{name}/node_modules/{name}");
            fs::create_dir_all(src.join(at).join(&dir)).unwrap();
            fs::write(src.join(at).join(&dir).join("index.js"), &name).unwrap();
            symlink(&dir, src.join(at).join(format!("to-{name}"))).unwrap();
        }
    }
    let names = landed(|| stoppable(&src, &t.path, "steps").unwrap());
    let once = |name: String| names.iter().filter(|n| **n == name).count() == 1;
    assert!((0..PACKAGES).all(|n| once(format!("s{n}"))), "{names:?}");
    assert!(!(0..PACKAGES).any(|n| once(format!("w{n}"))) && once("apps".into()));
    clone_tree_rooted(&src, &t.path, &rp("whole")).unwrap();
    assert_eq!(snapshot(&t.join("steps")), snapshot(&t.join("whole")));
}

#[test]
fn it_is_one_call_for_a_caller_that_cannot_be_stopped() {
    let t = Tmp::new();
    let src = t.join("base");
    fs::create_dir(&src).unwrap();
    base(&src);
    let names = landed(|| clone_tree_stoppable(&src, &t.path, &rp("dst")).unwrap());
    assert_eq!(names, ["dst"]);
}

/// A `RepoPath` is NFC, so an entry with another name cannot be named as the
/// destination of its own clone.
#[test]
fn a_name_that_is_not_nfc_stays_as_it_is() {
    let t = Tmp::new();
    let src = t.join("base");
    let name = "cafe\u{301}";
    fs::create_dir_all(src.join(name)).unwrap();
    stoppable(&src, &t.path, "dst").unwrap();
    let made = fs::read_dir(t.join("dst")).unwrap();
    let made: Vec<_> = made.map(|e| e.unwrap().file_name()).collect();
    assert_eq!(made, [name]);
}

#[test]
fn it_refuses_what_the_one_call_refuses_and_makes_nothing() {
    let t = Tmp::new();
    let src = t.join("base");
    fs::create_dir_all(src.join("sub")).unwrap();
    symlink("base", t.join("link")).unwrap();
    fs::write(t.join("file"), "f").unwrap();
    fs::create_dir(t.join("there")).unwrap();
    for (from, dst, code) in [
        ("base", "there", Code::Exists),
        ("base", "missing/dst", Code::NoSuchPath),
        ("base", "base/sub/dst", Code::InvalidInput),
        ("link", "dst", Code::NotDirectory),
        ("file", "dst", Code::NotDirectory),
        ("gone", "dst", Code::NoSuchPath),
    ] {
        let before = snapshot(&t.path);
        let whole = clone_tree_rooted(&t.join(from), &t.path, &rp(dst));
        let steps = stoppable(&t.join(from), &t.path, dst);
        assert_code(whole, code);
        assert_code(steps, code);
        assert_eq!(snapshot(&t.path), before, "{from} to {dst}");
    }
    let up = Arc::new(AtomicBool::new(true));
    let clone = || clone_tree_stoppable(&src, &t.path, &rp("dst"));
    assert_reason(with_walk_stop(up, clone), Code::Busy, "stopped");
    assert!(!t.join("dst").exists());
}
