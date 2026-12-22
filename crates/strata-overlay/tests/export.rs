//! Exports of a recorded version (overlay.md "Recorded versions"): exact
//! content, a target that appears whole or not at all, and nothing existing
//! ever touched.
mod common;

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::*;
use serde_json::json;
use strata_apfs::seams::set_before_open;
use strata_overlay::{EXPORT_TEMP_PREFIX, ExportRequest, Exported, checkpoint, export_checkpoint};
use strata_types::{
    Checkpoint, CheckpointId, CheckpointReason, Code, EntryKind, OverlayEntry, RepoPath,
    StrataError,
};

/// A workspace whose checkpoint has a file of every kind, and somewhere to
/// export to.
struct Fixture {
    w: World,
    cp: Checkpoint,
    out: PathBuf,
}

fn fixture() -> Fixture {
    let w = World::with(|main| {
        put(main, "docs/base.md", b"from the base\n");
        put(main, "docs/deep/base.bin", b"\0\x01\x02");
        put(main, "old-name.txt", b"moved\n");
        put(main, "dropped.txt", b"dropped\n");
        put_exec(main, "tool.sh", b"#!/bin/sh\n");
        put_link(main, "base-link", "docs/base.md");
    });
    w.write("docs/mine.md", b"from the session\n");
    fs::rename(w.ws.join("old-name.txt"), w.ws.join("new-name.txt")).unwrap();
    w.remove("dropped.txt");
    put_link(&w.ws, "my-link", "../outside");
    put_exec(&w.ws, "docs/run.sh", b"#!/bin/sh\necho hi\n");
    let cp = checkpoint(&w.ws_ref(), &w.base, None, CheckpointReason::BeforeRemove)
        .unwrap()
        .checkpoint;
    let out = w.tmp.join("out");
    fs::create_dir(&out).unwrap();
    Fixture { w, cp, out }
}

impl Fixture {
    fn export(&self, paths: &[&str], target: &Path) -> Result<Exported, StrataError> {
        let paths: Vec<RepoPath> = paths.iter().map(|p| rp(p)).collect();
        let req = ExportRequest {
            paths: &paths,
            target,
            protected: &[&self.w.main],
        };
        export_checkpoint(&self.w.store, &self.cp, &req)
    }

    /// What is in `out`: a failed export leaves nothing of its own.
    fn left(&self) -> Vec<String> {
        let names = fs::read_dir(&self.out).unwrap();
        names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

#[track_caller]
fn refused(r: Result<Exported, StrataError>, code: Code, reason: &str) -> StrataError {
    let e = r.unwrap_err();
    assert_eq!(
        (e.code, e.detail.as_ref().unwrap()["reason"].as_str()),
        (code, Some(reason)),
        "{e:?}"
    );
    e
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn files_come_out_exactly_as_the_checkpoint_had_them() {
    let f = fixture();
    let target = f.out.join("recovered");
    let before = f.w.store_files();
    let done = f
        .export(
            &[
                "docs",
                "new-name.txt",
                "my-link",
                "base-link",
                "tool.sh",
                "docs/mine.md",
            ],
            &target,
        )
        .unwrap();

    assert_eq!(
        (done.target.as_path(), done.files, done.symlinks),
        (target.as_path(), 6, 2)
    );
    let read = |p: &str| fs::read(target.join(p)).unwrap();
    assert_eq!(read("docs/base.md"), b"from the base\n");
    assert_eq!(read("docs/deep/base.bin"), b"\0\x01\x02");
    assert_eq!(read("docs/mine.md"), b"from the session\n");
    assert_eq!(read("new-name.txt"), b"moved\n");
    assert_eq!(done.bytes, 14 + 3 + 17 + 6 + 10 + 18);
    assert_eq!(
        fs::read_link(target.join("my-link")).unwrap(),
        Path::new("../outside")
    );
    assert_eq!(
        fs::read_link(target.join("base-link")).unwrap(),
        Path::new("docs/base.md")
    );
    assert_eq!(
        [
            mode(&target.join("tool.sh")),
            mode(&target.join("docs/run.sh"))
        ],
        [0o755, 0o755]
    );
    assert_eq!(mode(&target.join("docs/mine.md")), 0o644);
    assert_eq!(f.left(), ["recovered"]);
    assert_eq!(
        f.w.store_files(),
        before,
        "an export writes nothing to the store"
    );
    assert_eq!(f.w.read("docs/mine.md"), b"from the session\n");
}

#[test]
fn a_path_the_version_does_not_have_is_refused() {
    let f = fixture();
    for p in ["dropped.txt", "old-name.txt", "nowhere", "docs/mine.md/x"] {
        let e = refused(
            f.export(&["docs", p], &f.out.join("t")),
            Code::NoSuchPath,
            "not_in_version",
        );
        assert_eq!(e.detail.unwrap()["path"], p);
    }
    refused(f.export(&[], &f.out.join("t")), Code::InvalidInput, "paths");
    assert!(f.left().is_empty());
}

#[test]
fn whatever_is_at_the_target_stays_as_it_is() {
    let f = fixture();
    let at = |name: &str| f.out.join(name);
    fs::write(at("file"), b"mine").unwrap();
    fs::create_dir(at("empty")).unwrap();
    put(&at("full"), "docs/base.md", b"do not touch");
    symlink("/nowhere/at/all", at("dangling")).unwrap();
    let mut before = f.left();
    for name in ["file", "empty", "full", "dangling"] {
        refused(
            f.export(&["docs"], &at(name)),
            Code::Exists,
            "target_exists",
        );
    }
    assert_eq!(fs::read(at("file")).unwrap(), b"mine");
    assert_eq!(fs::read_dir(at("empty")).unwrap().count(), 0);
    assert_eq!(fs::read(at("full/docs/base.md")).unwrap(), b"do not touch");
    assert_eq!(
        fs::read_link(at("dangling")).unwrap(),
        Path::new("/nowhere/at/all")
    );
    let mut after = f.left();
    before.sort();
    after.sort();
    assert_eq!(after, before);
}

#[test]
fn nothing_is_created_where_strata_works_or_only_reads() {
    let f = fixture();
    let (alias, upper) = (f.out.join("alias"), f.w.tmp.join("MAIN"));
    symlink(&f.w.ws, &alias).unwrap();
    let mut inside = vec![
        f.w.root.join("new"),
        f.w.ws.join("new"),
        f.w.ws.join("docs/new"),
        f.w.base.dir.join("new"),
        f.w.main.join("new"),
        f.w.main.join("docs/new"),
        alias.join("new"),
        f.out.join("../main/new"),
    ];
    if upper.exists() {
        inside.push(upper.join("new"));
    }
    for target in &inside {
        refused(
            f.export(&["docs"], target),
            Code::InvalidInput,
            "target_protected",
        );
        assert!(!target.exists(), "{}", target.display());
    }
    assert!(!f.w.ws.join("docs").read_dir().unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(EXPORT_TEMP_PREFIX)
    }));
}

/// A checkout that is not there right now still is its owner's, however the
/// configuration or the target spells it.
#[test]
fn nothing_is_created_where_a_missing_checkout_belongs() {
    let f = fixture();
    fs::rename(&f.w.main, f.w.tmp.join("elsewhere")).unwrap();
    let alias = f.out.join("alias");
    symlink(&f.w.tmp, &alias).unwrap();
    let (main, linked) = (f.w.main.as_path(), alias.join("main"));
    let (other_case, indirect) = (f.w.tmp.join("MAIN"), f.out.join("../main"));
    let paths = [rp("docs")];
    for (configured, target) in [
        (main, main),
        (main, &other_case),
        (main, &indirect),
        (main, &linked),
        (&linked, main),
    ] {
        let req = ExportRequest {
            paths: &paths,
            target,
            protected: &[configured],
        };
        refused(
            export_checkpoint(&f.w.store, &f.cp, &req),
            Code::InvalidInput,
            "target_protected",
        );
    }
    assert!(!main.exists());
    // Another name beside it is free.
    f.export(&["docs"], &f.w.tmp.join("main2")).unwrap();
}

#[test]
fn a_target_must_name_a_new_directory_in_one_that_exists() {
    let f = fixture();
    for target in [Path::new("relative"), Path::new("/"), &f.out.join("..")] {
        refused(f.export(&["docs"], target), Code::InvalidInput, "target");
    }
    let e = refused(
        f.export(&["docs"], &f.out.join("no/such/parent")),
        Code::NoSuchPath,
        "target_parent_missing",
    );
    assert_eq!(e.detail.unwrap()["path"], json!(f.out.join("no/such")));
    assert!(f.left().is_empty());
}

/// Call `act` once, when this thread is about to use `name`: a file to copy, or
/// the target once the copy is complete.
fn arm(name: &'static str, act: impl Fn() + 'static) {
    let armed = Cell::new(true);
    set_before_open(Some(Box::new(move |_, opened| {
        if opened == name && armed.replace(false) {
            act();
        }
    })));
}

fn before<T>(name: &'static str, act: impl Fn() + 'static, f: impl FnOnce() -> T) -> T {
    arm(name, act);
    let out = f();
    set_before_open(None);
    out
}

/// The unfinished copy in `out`.
fn unfinished(out: &Path) -> PathBuf {
    let mut paths = fs::read_dir(out).unwrap().map(|e| e.unwrap().path());
    let private = |p: &PathBuf| {
        let name = p.file_name().unwrap().to_str().unwrap();
        name.starts_with(EXPORT_TEMP_PREFIX)
    };
    paths.find(private).unwrap()
}

#[test]
fn a_name_taken_during_the_copy_is_not_replaced() {
    let f = fixture();
    let target = f.out.join("t");
    let theirs = target.clone();
    let take = move || put(&theirs, "docs/mine.md", b"theirs");
    let r = before("t", take, || f.export(&["docs"], &target));
    refused(r, Code::Exists, "target_exists");
    assert_eq!(fs::read(target.join("docs/mine.md")).unwrap(), b"theirs");
    assert_eq!(fs::read_dir(target.join("docs")).unwrap().count(), 1);
    assert_eq!(f.left(), ["t"]);
}

#[test]
fn a_copy_that_cannot_be_removed_is_named() {
    let f = fixture();
    let dir = f.out.clone();
    let lock = move || fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let r = before("t", lock, || f.export(&["docs"], &f.out.join("t")));
    fs::set_permissions(&f.out, fs::Permissions::from_mode(0o755)).unwrap();

    let e = r.unwrap_err();
    assert_eq!(e.code, Code::ReadOnly, "{e:?}");
    let left = PathBuf::from(e.detail.unwrap()["leftover"].as_str().unwrap());
    assert!(e.message.contains(left.to_str().unwrap()), "{}", e.message);
    assert_eq!(left, unfinished(&f.out));
    assert_eq!(f.left().len(), 1);
}

/// Renaming the directory the target is in takes the unfinished copy along.
/// The export stops and removes it where it is.
#[test]
fn a_copy_whose_directory_moved_is_still_removed() {
    let f = fixture();
    let moved = f.w.tmp.join("moved");
    let (from, to) = (f.out.clone(), moved.clone());
    let rename = move || fs::rename(&from, &to).unwrap();
    let r = before("base.md", rename, || f.export(&["docs"], &f.out.join("t")));
    let e = refused(r, Code::NoSuchPath, "export_moved");
    assert_eq!(e.detail.unwrap().get("leftover"), None);
    assert!(!f.out.exists());
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
}

#[test]
fn a_copy_that_was_moved_where_it_cannot_be_removed_is_named_there() {
    let f = fixture();
    let moved = f.w.tmp.join("moved");
    let chmod = |dir: &Path, mode| fs::set_permissions(dir, fs::Permissions::from_mode(mode));
    let (from, to) = (f.out.clone(), moved.clone());
    let rename = move || {
        fs::rename(&from, &to).unwrap();
        chmod(&to, 0o555).unwrap();
    };
    let r = before("base.md", rename, || f.export(&["docs"], &f.out.join("t")));
    chmod(&moved, 0o755).unwrap();
    let e = refused(r, Code::NoSuchPath, "export_moved");
    assert_eq!(e.detail.unwrap()["leftover"], json!(unfinished(&moved)));
}

#[test]
fn a_deleted_copy_is_not_reported_as_left() {
    for (with_its_directory, file_there) in [(false, false), (true, false), (true, true)] {
        let f = fixture();
        let out = f.out.clone();
        let delete = move || {
            if !with_its_directory {
                return fs::remove_dir_all(unfinished(&out)).unwrap();
            }
            fs::remove_dir_all(&out).unwrap();
            if file_there {
                fs::write(&out, b"theirs").unwrap();
            }
        };
        let r = before("base.md", delete, || f.export(&["docs"], &f.out.join("t")));
        let e = refused(r, Code::NoSuchPath, "export_moved");
        assert_eq!(e.detail.unwrap().get("leftover"), None);
        assert!(with_its_directory || f.left().is_empty());
        assert!(!file_there || fs::read(&f.out).unwrap() == b"theirs");
    }
}

/// Then it is not known to be deleted, and not said to be there either.
#[test]
fn a_copy_that_cannot_be_looked_at_may_be_left() {
    let f = fixture();
    let out = f.out.clone();
    let hide = move || {
        fs::remove_dir_all(unfinished(&out)).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0)).unwrap();
    };
    let r = before("base.md", hide, || f.export(&["docs"], &f.out.join("t")));
    fs::set_permissions(&f.out, fs::Permissions::from_mode(0o755)).unwrap();
    let e = r.unwrap_err();
    assert!(e.message.contains("may be left at"), "{}", e.message);
    let named = PathBuf::from(e.detail.unwrap()["leftover"].as_str().unwrap());
    assert_eq!(named.parent(), Some(f.out.as_path()));
}

/// Whoever moves the unfinished copy into another directory, or gives it
/// another name, means to keep it.
#[test]
fn a_copy_somebody_took_is_left_alone_and_named() {
    for moved in [true, false] {
        let f = fixture();
        let theirs = f.w.tmp.join("theirs");
        fs::create_dir(&theirs).unwrap();
        let (out, dir) = (f.out.clone(), theirs.clone());
        let take = move || {
            let copy = unfinished(&out);
            let kept = if moved {
                dir.join(copy.file_name().unwrap())
            } else {
                // Also a name that starts like its own.
                copy.with_added_extension("mine")
            };
            fs::rename(copy, &kept).unwrap();
            fs::write(kept.join("mine.txt"), b"mine").unwrap();
        };
        let r = before("base.bin", take, || f.export(&["docs"], &f.out.join("t")));
        let e = refused(r, Code::NoSuchPath, "export_moved");
        let kept = unfinished(if moved { &theirs } else { &f.out });
        assert_eq!(e.detail.unwrap()["leftover"], json!(kept));
        assert_eq!(fs::read(kept.join("mine.txt")).unwrap(), b"mine");
        assert!(kept.join("docs/base.md").exists());
        assert_eq!(f.left().len(), usize::from(!moved));
    }
}

/// The same while the export is removing it.
#[test]
fn a_copy_renamed_during_its_removal_is_named() {
    let f = fixture();
    let (out, kept) = (f.out.clone(), f.out.join("kept"));
    let to = kept.clone();
    let take_target = move || {
        fs::create_dir(out.join("t")).unwrap();
        let (copy, to) = (unfinished(&out), to.clone());
        arm("docs", move || fs::rename(&copy, &to).unwrap());
    };
    let r = before("t", take_target, || f.export(&["docs"], &f.out.join("t")));
    let e = refused(r, Code::Exists, "target_exists");
    assert_eq!(e.detail.unwrap()["leftover"], json!(kept));
    assert!(kept.is_dir());
}

/// What another process puts in the place of the unfinished copy is not
/// written to, not passed off as the export and not removed.
#[test]
fn a_directory_put_in_the_place_of_the_copy_stays_as_it_is() {
    for (when, target_taken) in [("base.md", false), ("t", true), ("t", false)] {
        let f = fixture();
        let (out, target) = (f.out.clone(), f.out.join("t"));
        let replace = move || {
            let copy = unfinished(&out);
            fs::rename(&copy, out.join("away")).unwrap();
            put(&copy, "docs/theirs.md", b"theirs");
            if target_taken {
                fs::create_dir(out.join("t")).unwrap();
            }
        };
        let r = before(when, replace, || f.export(&["docs"], &target));
        let e = if target_taken {
            refused(r, Code::Exists, "target_exists")
        } else {
            refused(r, Code::NoSuchPath, "export_moved")
        };
        assert_eq!(e.detail.unwrap()["leftover"], json!(f.out.join("away")));
        // Replaced at the last moment, it got the target's name.
        let renamed = when == "t" && !target_taken;
        let theirs = if renamed { target } else { unfinished(&f.out) };
        assert_eq!(fs::read(theirs.join("docs/theirs.md")).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(theirs.join("docs")).unwrap().count(), 1);
    }
}

#[test]
fn missing_content_is_listed_and_nothing_is_created() {
    let f = fixture();
    let blob = f.w.store.put_bytes(b"from the session\n").unwrap();
    fs::remove_file(
        f.w.root
            .join("store/blobs")
            .join(&blob.as_str()[..2])
            .join(blob.as_str()),
    )
    .unwrap();
    let missing = |r| {
        let e = refused(r, Code::NoSuchPath, "content_missing")
            .detail
            .unwrap();
        (
            e["missing_total"].as_u64().unwrap(),
            e["missing"][0].clone(),
        )
    };
    let (n, first) = missing(f.export(&["docs"], &f.out.join("t")));
    assert_eq!(
        (n, first),
        (1, json!({ "path": "docs/mine.md", "why": "blob_missing" }))
    );
    f.export(&["docs/base.md"], &f.out.join("still-there"))
        .unwrap();

    fs::rename(&f.w.base.dir, f.w.tmp.join("retired")).unwrap();
    let (n, first) = missing(f.export(&["docs"], &f.out.join("t")));
    assert_eq!((n, first["why"].as_str()), (3, Some("base_missing")));
    f.export(&["docs/run.sh"], &f.out.join("own-copy")).unwrap();
    assert!(!f.out.join("t").exists());
}

/// The checkpoint's own copies are kept longer than its base. They come out
/// without it; what only the base could tell is refused, never left out.
#[test]
fn a_recorded_file_outlives_its_base() {
    let mut f = fixture();
    f.cp.base.tree = serde_json::from_value(json!("0".repeat(40))).unwrap();
    let target = f.out.join("own");
    let done = f
        .export(
            &["docs/mine.md", "docs/run.sh", "new-name.txt", "my-link"],
            &target,
        )
        .unwrap();
    assert_eq!((done.files, done.symlinks), (3, 1));
    assert_eq!(
        fs::read(target.join("docs/mine.md")).unwrap(),
        b"from the session\n"
    );
    assert_eq!(fs::read(target.join("new-name.txt")).unwrap(), b"moved\n");
    assert_eq!(mode(&target.join("docs/run.sh")), 0o755);

    for p in ["docs", "docs/base.md", "dropped.txt", "nowhere"] {
        let e = refused(
            f.export(&["docs/mine.md", p], &f.out.join("t")),
            Code::NoSuchPath,
            "base_missing",
        );
        assert_eq!(e.detail.unwrap()["path"], p);
        assert!(
            e.message.contains("no longer in the store"),
            "{}",
            e.message
        );
    }
    assert_eq!(f.left(), ["own"]);
}

#[test]
fn a_damaged_copy_stops_the_export_and_leaves_nothing() {
    let f = fixture();
    let stored = f.w.base.dir.join("docs/deep/base.bin");
    fs::remove_file(&stored).unwrap();
    fs::write(&stored, b"\0\x01\x03").unwrap();
    refused(
        f.export(&["docs"], &f.out.join("t")),
        Code::Corrupt,
        "content_mismatch",
    );
    assert!(f.left().is_empty());

    fs::remove_file(&stored).unwrap();
    symlink("/etc/passwd", &stored).unwrap();
    refused(
        f.export(&["docs"], &f.out.join("t")),
        Code::Corrupt,
        "content_mismatch",
    );
    assert!(f.left().is_empty());
}

/// Two names one volume does not tell apart: neither file may win silently.
#[test]
fn names_that_clash_on_the_target_volume_stop_the_export() {
    let f = fixture();
    if strata_apfs::volume_caps(&f.out).unwrap().case_sensitive {
        return;
    }
    let untracked = |p: &str, b: &[u8]| OverlayEntry {
        path: rp(p),
        kind: EntryKind::Untracked {
            blob: f.w.store.put_bytes(b).unwrap(),
        },
        mode: 0o100644,
    };
    let cp = Checkpoint {
        id: CheckpointId::try_from(1u64).unwrap(),
        session: f.w.sid.clone(),
        repo: f.w.repo.clone(),
        base: f.w.base.r#gen.clone(),
        at: t(60),
        reason: CheckpointReason::BeforePublish,
        entries: vec![untracked("x/NAME", b"upper"), untracked("x/name", b"lower")],
    };
    let export = |paths: &[RepoPath], name: &str| {
        let req = ExportRequest {
            paths,
            target: &f.out.join(name),
            protected: &[],
        };
        export_checkpoint(&f.w.store, &cp, &req)
    };
    refused(export(&[rp("x")], "t"), Code::Exists, "name_clash");
    assert!(f.left().is_empty());
    export(&[rp("x/name")], "one").unwrap();
    assert_eq!(fs::read(f.out.join("one/x/name")).unwrap(), b"lower");
}
