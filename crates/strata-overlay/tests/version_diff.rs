//! Diffs between recorded versions (overlay.md "Recorded versions"): across
//! bases, every kind of change, the limits and what they report, content that
//! is gone.
mod common;

use std::fs;
use std::path::Path;

use common::*;
use strata_overlay::{
    Base, ChangeKind, ContentChange, Cut, CutReason, DiffLimits, FileChange, Gone, Version,
    VersionDiff, checkpoint, diff_versions,
};
use strata_types::{Checkpoint, CheckpointId, CheckpointReason, Code, EntryKind, OverlayEntry};

const NEVER_CUT: DiffLimits = DiffLimits {
    files: 10_000,
    file_bytes: 1 << 30,
    text_bytes: 1 << 30,
};

fn world(files: &[(&str, &[u8])]) -> World {
    World::with(|main| write_all(main, files))
}

fn write_all(dir: &Path, files: &[(&str, &[u8])]) {
    for (p, b) in files {
        put(dir, p, b);
    }
}

/// Records a checkpoint of `entries` on `base` and reads it back.
fn record(w: &World, base: &Base, mut entries: Vec<OverlayEntry>) -> Checkpoint {
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let id = w
        .store
        .record_checkpoint(Checkpoint {
            id: CheckpointId::try_from(1u64).unwrap(),
            session: w.sid.clone(),
            repo: w.repo.clone(),
            base: base.r#gen.clone(),
            at: t(50),
            reason: CheckpointReason::Manual {
                message: "m".into(),
            },
            entries,
        })
        .expect("record checkpoint");
    w.store.checkpoint(&w.sid, id).unwrap()
}

fn version(w: &World, base: &Base, entries: Vec<OverlayEntry>) -> Version {
    Version::of_checkpoint(&w.store, &record(w, base, entries)).unwrap()
}

fn entry(
    w: &World,
    path: &str,
    mode: u32,
    bytes: &[u8],
    kind: impl FnOnce(strata_types::BlobId) -> EntryKind,
) -> OverlayEntry {
    OverlayEntry {
        path: rp(path),
        kind: kind(w.store.put_bytes(bytes).unwrap()),
        mode,
    }
}

fn modified(w: &World, path: &str, bytes: &[u8]) -> OverlayEntry {
    entry(w, path, 0o100644, bytes, |blob| EntryKind::Modified {
        blob,
    })
}

fn added(w: &World, path: &str, bytes: &[u8]) -> OverlayEntry {
    entry(w, path, 0o100644, bytes, |blob| EntryKind::Untracked {
        blob,
    })
}

fn renamed(w: &World, from: &str, to: &str, bytes: &[u8]) -> OverlayEntry {
    entry(w, to, 0o100644, bytes, |blob| EntryKind::Renamed {
        from: rp(from),
        blob,
    })
}

fn deleted(path: &str) -> OverlayEntry {
    OverlayEntry {
        path: rp(path),
        kind: EntryKind::Deleted,
        mode: 0,
    }
}

fn diff(w: &World, old: &Version, new: &Version) -> VersionDiff {
    diff_versions(&w.store, old, new, &[], 0, &NEVER_CUT).unwrap()
}

/// `path kind` lines; a rename shows where it came from.
fn summary(d: &VersionDiff) -> Vec<String> {
    let line = |f: &FileChange| match &f.kind {
        ChangeKind::Added => format!("A {}", f.path),
        ChangeKind::Modified => format!("M {}", f.path),
        ChangeKind::Deleted => format!("D {}", f.path),
        ChangeKind::Renamed { from } => format!("R {from} -> {}", f.path),
    };
    d.files.iter().map(line).collect()
}

fn text(f: &FileChange) -> String {
    match &f.content {
        ContentChange::Text { hunks, .. } => hunks.iter().map(|h| h.text.as_str()).collect(),
        other => panic!("{}: not text: {other:?}", f.path),
    }
}

fn only(d: &VersionDiff) -> &FileChange {
    assert_eq!(d.files.len(), 1, "{:?}", summary(d));
    &d.files[0]
}

#[test]
fn versions_on_different_bases_are_compared_whole() {
    let w = world(&[
        ("both.txt", b"base\n"),
        ("landed.txt", b"base\n"),
        ("upstream.txt", b"one\ntwo\n"),
        ("dropped.txt", b"x\n"),
        ("mine.txt", b"base\n"),
    ]);
    let old = version(
        &w,
        &w.base,
        vec![
            modified(&w, "both.txt", b"session\n"),
            modified(&w, "landed.txt", b"landed\n"),
            modified(&w, "mine.txt", b"first try\n"),
        ],
    );
    let (base2, _) = w.next_base(|main| {
        write_all(
            main,
            &[("both.txt", b"upstream\n"), ("landed.txt", b"landed\n")],
        );
        write_all(main, &[("upstream.txt", b"one\n2\n"), ("new.txt", b"n\n")]);
        fs::remove_file(main.join("dropped.txt")).unwrap();
    });
    // On the new base the session keeps `both.txt`, has nothing left to say
    // about `landed.txt`, and changed `mine.txt` again.
    let new = version(
        &w,
        &base2,
        vec![
            modified(&w, "both.txt", b"session\n"),
            modified(&w, "mine.txt", b"second try\n"),
        ],
    );

    let d = diff(&w, &old, &new);
    // `both.txt` and `landed.txt` read the same in both versions although
    // their bases, or their overlays, differ.
    assert_eq!(
        summary(&d),
        ["D dropped.txt", "M mine.txt", "A new.txt", "M upstream.txt"]
    );
    assert_eq!(text(&d.files[1]), "-first try\n+second try\n");
    assert_eq!(text(&d.files[3]), " one\n-two\n+2\n");
    assert_eq!(
        (
            d.totals.files,
            d.totals.added,
            d.totals.modified,
            d.totals.deleted
        ),
        (4, 1, 2, 1)
    );
    assert!(!d.truncated);

    let back = diff(&w, &new, &old);
    assert_eq!(
        summary(&back),
        ["A dropped.txt", "M mine.txt", "D new.txt", "M upstream.txt"]
    );
}

#[test]
fn a_checkpoint_against_its_base_shows_what_the_session_changed() {
    let w = World::new();
    w.write("src/lib.rs", b"pub fn b() {}\n");
    w.write("notes.txt", b"new\n");
    let cp = checkpoint(&w.ws_ref(), &w.base, None, CheckpointReason::BeforePublish).unwrap();
    let new = Version::of_checkpoint(&w.store, &cp.checkpoint).unwrap();
    let before = w.store_files();

    let d = diff(&w, &new.without_changes(), &new);
    assert_eq!(summary(&d), ["A notes.txt", "M src/lib.rs"]);
    assert_eq!(text(&d.files[1]), "-pub fn a() {}\n+pub fn b() {}\n");
    assert!(diff(&w, &new, &new).files.is_empty());
    assert_eq!(w.store_files(), before, "a diff writes nothing");
}

#[test]
fn every_kind_of_content_is_named_for_what_it_is() {
    let w = World::with(|main| {
        write_all(
            main,
            &[
                ("bin", b"\0one"),
                ("gone.txt", b"a\nb\n"),
                ("run.sh", b"#!\n"),
                ("was-file", b"f\n"),
            ],
        );
        write_all(main, &[("latin1.txt", b"caf\xe9\n")]);
        put_link(main, "link", "old/target");
    });
    let link = |path: &str, target: &[u8]| {
        entry(&w, path, 0o120000, target, |blob| EntryKind::Modified {
            blob,
        })
    };
    let new = version(
        &w,
        &w.base,
        vec![
            modified(&w, "bin", b"\0two"),
            deleted("gone.txt"),
            modified(&w, "latin1.txt", b"caf\xe9s\n"),
            link("link", b"new/target"),
            entry(&w, "run.sh", 0o100755, b"#!\n", |blob| {
                EntryKind::Modified { blob }
            }),
            link("was-file", b"elsewhere"),
        ],
    );
    let d = diff(&w, &new.without_changes(), &new);
    let at = |p: &str| d.files.iter().find(|f| f.path.as_str() == p).unwrap();

    assert_eq!(at("bin").content, ContentChange::Binary);
    let sizes = [&at("bin").old, &at("bin").new].map(|s| s.as_ref().unwrap().size);
    assert_eq!(sizes, [Some(4), Some(4)]);

    assert_eq!(
        (&at("gone.txt").kind, at("gone.txt").new.is_none()),
        (&ChangeKind::Deleted, true)
    );
    assert_eq!(text(at("gone.txt")), "-a\n-b\n");

    let (some, none) = (|s: &str| Some(s.to_owned()), None);
    assert_eq!(
        at("link").content,
        ContentChange::Symlink {
            old: some("old/target"),
            new: some("new/target")
        }
    );
    assert_eq!(
        at("was-file").content,
        ContentChange::Symlink {
            old: none,
            new: some("elsewhere")
        }
    );

    let modes = [&at("run.sh").old, &at("run.sh").new].map(|s| s.as_ref().unwrap().mode);
    assert_eq!(modes, [0o100644, 0o100755]);
    assert_eq!(at("run.sh").content, ContentChange::Same);

    let ContentChange::Text { lossy, .. } = at("latin1.txt").content else {
        panic!("not text")
    };
    assert!(lossy);
    assert_eq!(text(at("latin1.txt")), "-caf\u{fffd}\n+caf\u{fffd}s\n");
}

#[test]
fn a_file_that_becomes_a_link_to_its_own_text_is_not_unchanged() {
    let w = world(&[("f", b"target")]);
    let same_bytes = entry(&w, "f", 0o120000, b"target", |blob| EntryKind::Modified {
        blob,
    });
    let new = version(&w, &w.base, vec![same_bytes]);
    let d = diff(&w, &new.without_changes(), &new);
    assert_eq!(
        only(&d).content,
        ContentChange::Symlink {
            old: None,
            new: Some("target".into())
        }
    );
}

#[test]
fn renames_are_followed_across_versions_and_bases() {
    let w = world(&[
        ("a.txt", b"one\ntwo\n"),
        ("keep.txt", b"k\n"),
        ("up.txt", b"upstream moves this\n"),
    ]);
    let base = w.base.clone();
    let plain = version(&w, &base, vec![]);
    let moved = version(
        &w,
        &base,
        vec![renamed(&w, "a.txt", "b.txt", b"one\ntwo\n")],
    );
    let again = version(
        &w,
        &base,
        vec![renamed(&w, "a.txt", "c.txt", b"one\nTWO\n")],
    );

    let d = diff(&w, &plain, &moved);
    assert_eq!(summary(&d), ["R a.txt -> b.txt"]);
    assert_eq!(only(&d).content, ContentChange::Same);
    assert_eq!(summary(&diff(&w, &moved, &plain)), ["R b.txt -> a.txt"]);

    // One base file under two names, though its content differs as well.
    let d = diff(&w, &moved, &again);
    assert_eq!(summary(&d), ["R b.txt -> c.txt"]);
    assert_eq!(text(only(&d)), " one\n-two\n+TWO\n");

    // Upstream's own move is in no overlay: found by its content.
    let (base2, _) =
        w.next_base(|main| fs::rename(main.join("up.txt"), main.join("moved-up.txt")).unwrap());
    let on2 = version(
        &w,
        &base2,
        vec![renamed(&w, "a.txt", "c.txt", b"one\nTWO\n")],
    );
    assert_eq!(
        summary(&diff(&w, &moved, &on2)),
        ["R b.txt -> c.txt", "R up.txt -> moved-up.txt"]
    );
    let t = diff(&w, &moved, &on2).totals;
    assert_eq!((t.files, t.renamed), (2, 2));
}

#[test]
fn paths_select_changes_after_renames_are_paired() {
    let w = world(&[
        ("dir/a.txt", b"moved\n"),
        ("dir/b.txt", b"b\n"),
        ("dir.txt", b"d\n"),
        ("same.txt", b"s\n"),
    ]);
    let new = version(
        &w,
        &w.base,
        vec![
            renamed(&w, "dir/a.txt", "out/a.txt", b"moved\n"),
            modified(&w, "dir/b.txt", b"B\n"),
            modified(&w, "dir.txt", b"D\n"),
        ],
    );
    let old = new.without_changes();
    let at = |paths: &[&str]| {
        let paths: Vec<_> = paths.iter().map(|p| rp(p)).collect();
        diff_versions(&w.store, &old, &new, &paths, 0, &NEVER_CUT)
    };
    assert_eq!(
        summary(&at(&["dir"]).unwrap()),
        ["M dir/b.txt", "R dir/a.txt -> out/a.txt"]
    );
    assert_eq!(
        summary(&at(&["out/a.txt"]).unwrap()),
        ["R dir/a.txt -> out/a.txt"]
    );
    assert_eq!(
        summary(&at(&["dir.txt", "out"]).unwrap()),
        ["M dir.txt", "R dir/a.txt -> out/a.txt"]
    );
    // There and unchanged is an answer; in neither version is a mistake.
    assert_eq!(at(&["same.txt"]).unwrap().totals.files, 0);
    let e = at(&["dir", "nowhere"]).unwrap_err();
    assert_eq!(
        (e.code, e.detail.unwrap()["path"].as_str()),
        (Code::NoSuchPath, Some("nowhere"))
    );
}

#[test]
fn the_file_limit_says_how_many_are_left_and_where_to_go_on() {
    let w = World::new();
    let new = version(
        &w,
        &w.base,
        (0..7)
            .map(|i| added(&w, &format!("n{i}"), b"x\n"))
            .collect(),
    );
    let old = new.without_changes();
    let limits = DiffLimits {
        files: 3,
        ..NEVER_CUT
    };
    let page = |skip| diff_versions(&w.store, &old, &new, &[], skip, &limits).unwrap();

    let first = page(0);
    assert_eq!(
        (first.totals.files, first.truncated, first.next),
        (7, true, Some(3))
    );
    assert_eq!(
        first.truncation,
        [Cut {
            reason: CutReason::FileLimit,
            count: 4,
            limit: Some(3)
        }]
    );
    let (second, third) = (page(3), page(6));
    assert_eq!(
        second.truncation,
        [Cut {
            reason: CutReason::FileLimit,
            count: 1,
            limit: Some(3)
        }]
    );
    assert_eq!((third.truncated, third.next), (false, None));
    let all: Vec<String> = [first, second, third].iter().flat_map(summary).collect();
    assert_eq!(all, summary(&diff(&w, &old, &new)));
}

#[test]
fn large_files_and_long_diffs_are_cut_and_counted() {
    let lines = |edit: &str| -> Vec<u8> {
        (0..60)
            .map(|i| {
                if i % 20 == 5 {
                    format!("{edit} {i}\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect::<String>()
            .into()
    };
    let w = world(&[
        ("big", &[b'x'; 5000]),
        ("three-hunks", &lines("old")),
        ("z", b"z\n"),
    ]);
    let new = version(
        &w,
        &w.base,
        vec![
            modified(&w, "big", b"small now\n"),
            modified(&w, "three-hunks", &lines("new")),
            modified(&w, "z", b"Z\n"),
        ],
    );
    let old = new.without_changes();
    let cut = |limits| diff_versions(&w.store, &old, &new, &[], 0, &limits).unwrap();

    let whole = cut(DiffLimits {
        file_bytes: 4999,
        ..NEVER_CUT
    });
    assert_eq!(
        whole.files[0].content,
        ContentChange::Omitted {
            reason: CutReason::FileTooLarge
        }
    );
    assert_eq!(
        whole.truncation,
        [Cut {
            reason: CutReason::FileTooLarge,
            count: 1,
            limit: Some(4999)
        }]
    );
    assert!(
        !cut(DiffLimits {
            file_bytes: 5000,
            ..NEVER_CUT
        })
        .truncated,
        "the limit itself still fits"
    );

    // Room for one of the three hunks and, after it, for the last file.
    let ContentChange::Text { hunks, .. } = &whole.files[1].content else {
        panic!("not text")
    };
    assert_eq!(hunks.len(), 3);
    let room = (hunks[0].text.len() + 10) as u64;
    let some = cut(DiffLimits {
        file_bytes: 4999,
        text_bytes: room,
        ..NEVER_CUT
    });
    let ContentChange::Text {
        hunks: shown,
        omitted_hunks,
        added,
        removed,
        ..
    } = &some.files[1].content
    else {
        panic!("not text")
    };
    assert_eq!(
        (shown.as_slice(), *omitted_hunks),
        (&hunks[..1], 2),
        "whole hunks, in order"
    );
    assert_eq!(
        (*added, *removed),
        (3, 3),
        "the counts are the file's, not the shown part's"
    );
    assert_eq!(text(&some.files[2]), "-z\n+Z\n");
    let reasons: Vec<_> = some
        .truncation
        .iter()
        .map(|c| (c.reason, c.count))
        .collect();
    assert_eq!(
        reasons,
        [(CutReason::FileTooLarge, 1), (CutReason::TextLimit, 1)]
    );

    // No text at all: a list of what changed.
    let names = cut(DiffLimits {
        text_bytes: 0,
        ..NEVER_CUT
    });
    assert_eq!(summary(&names), ["M big", "M three-hunks", "M z"]);
    assert_eq!(
        names.truncation,
        [Cut {
            reason: CutReason::TextLimit,
            count: 3,
            limit: Some(0)
        }]
    );
}

#[test]
fn a_comparison_that_would_take_too_long_is_given_up() {
    let body = |tag: &str| -> Vec<u8> {
        (0..12_000)
            .map(|i| format!("{tag}{i}\n"))
            .collect::<String>()
            .into()
    };
    let w = world(&[("a", &body("a")), ("b", b"b\n")]);
    let new = version(
        &w,
        &w.base,
        vec![modified(&w, "a", &body("b")), modified(&w, "b", b"B\n")],
    );
    let d = diff(&w, &new.without_changes(), &new);
    assert_eq!(
        d.files[0].content,
        ContentChange::Omitted {
            reason: CutReason::WorkLimit
        }
    );
    assert_eq!(
        d.truncation,
        [Cut {
            reason: CutReason::WorkLimit,
            count: 1,
            limit: None
        }]
    );
    assert_eq!(
        text(&d.files[1]),
        "-b\n+B\n",
        "the other files are still compared"
    );
}

#[test]
fn content_that_is_gone_is_said_to_be_gone() {
    let w = world(&[("a.txt", b"base a\n"), ("b.txt", b"base b\n")]);
    let new = version(
        &w,
        &w.base,
        vec![modified(&w, "a.txt", b"mine\n"), deleted("b.txt")],
    );
    let old = new.without_changes();
    let blob = w.store.put_bytes(b"mine\n").unwrap();
    let blob_file = w
        .root
        .join("store/blobs")
        .join(&blob.as_str()[..2])
        .join(blob.as_str());
    fs::remove_file(blob_file).unwrap();

    let d = diff(&w, &old, &new);
    let gone = |old, new| ContentChange::Unavailable { old, new };
    assert_eq!(d.files[0].content, gone(None, Some(Gone::BlobMissing)));
    assert_eq!(d.files[0].new.as_ref().unwrap().size, None);
    assert_eq!(text(&d.files[1]), "-base b\n");
    assert!(!d.truncated, "gone is not cut: no limit brings it back");

    fs::rename(&w.base.dir, w.tmp.join("retired")).unwrap();
    let d = diff(&w, &old, &new);
    assert_eq!(
        d.files[0].content,
        gone(Some(Gone::BaseMissing), Some(Gone::BlobMissing))
    );
    assert_eq!(d.files[1].content, gone(Some(Gone::BaseMissing), None));
}

#[test]
fn changed_bytes_in_the_store_are_never_shown_as_history() {
    let w = world(&[("a.txt", b"base\n")]);
    let new = version(&w, &w.base, vec![modified(&w, "a.txt", b"mine\n")]);
    let stored = w.base.dir.join("a.txt");
    fs::remove_file(&stored).unwrap();
    fs::write(&stored, b"evil\n").unwrap();
    let e = diff_versions(&w.store, &new.without_changes(), &new, &[], 0, &NEVER_CUT).unwrap_err();
    assert_eq!(
        (e.code, e.detail.unwrap()["reason"].as_str()),
        (Code::Corrupt, Some("content_mismatch"))
    );
}

#[test]
fn a_reaped_base_is_an_error_not_an_empty_version() {
    let w = World::new();
    let mut cp = record(&w, &w.base, vec![]);
    cp.base.tree = strata_types::TreeOid::try_from("e".repeat(40)).unwrap();
    let e = Version::of_checkpoint(&w.store, &cp).unwrap_err();
    assert_eq!(
        (e.code, e.detail.unwrap()["reason"].as_str()),
        (Code::NoSuchPath, Some("base_missing"))
    );
}
