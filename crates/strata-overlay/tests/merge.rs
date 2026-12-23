//! The three-way merge of two workspaces (overlay.md, "Three-way merge").
//!
//! Every clean merge here is built twice, from `ours` with `apply` on it and
//! from the base with `overlay` on it, and both have to be the same tree.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use common::*;
use strata_overlay::{
    Merge, MergeConflict, MergeConflictKind, MergeInput, MergeOptions, MergeState, Overlay,
    PreviewBlobs, checkpoint, merge_states, project, state_changes,
};
use strata_types::{CheckpointReason, Code, EntryKind, RepoPath};

// ---------------------------------------------------------------- helpers

/// What is done to one path of the base.
enum To<'a> {
    Has(&'a [u8]),
    Runs(&'a [u8]),
    Links(&'a str),
    Gone,
    /// It is the file that was at this path.
    Was(&'a str),
}
use To::{Gone, Has, Links, Runs, Was};

/// `n` numbered lines, some of them replaced.
fn lines(n: usize, edit: &[(usize, &str)]) -> Vec<u8> {
    let mut v: Vec<String> = (1..=n).map(|i| format!("line {i}")).collect();
    for (i, s) in edit {
        v[*i - 1] = (*s).to_owned();
    }
    (v.join("\n") + "\n").into_bytes()
}

fn world() -> World {
    World::with(|m| {
        put(m, "a.txt", &lines(20, &[]));
        put(m, "b.txt", &lines(20, &[(1, "this is b")]));
        put(m, "dir/x.txt", b"x\n");
        put(m, "dir/y.txt", b"y\n");
        put_exec(m, "run.sh", b"#!/bin/sh\necho 1\necho 2\necho 3\n");
        put_link(m, "link", "a.txt");
        put(m, "data.bin", b"\0one");
        put(m, "empty", b"");
        put(m, "yarn.lock", b"1\n");
        put(m, ".strata/lww", b"yarn.lock\n");
        put(m, ".gitignore", b"*.log\n");
    })
}

/// The changes of a workspace that is the base with `edits` made to it, in
/// their order.
fn state(w: &World, edits: &[(&str, To)]) -> Overlay {
    for e in fs::read_dir(&w.ws).unwrap().flatten() {
        if e.file_name() != ".git" {
            w.remove(e.file_name().to_str().unwrap());
        }
    }
    let base = format!("{}/.", w.base.dir.display());
    let copied = Command::new("/bin/cp")
        .args(["-Rc", &base])
        .arg(&w.ws)
        .status();
    assert!(copied.unwrap().success());
    for (path, to) in edits {
        match to {
            Has(bytes) => w.write(path, bytes),
            Runs(bytes) => put_exec(&w.ws, path, bytes),
            Links(target) => put_link(&w.ws, path, target),
            Gone => w.remove(path),
            Was(old) => {
                fs::create_dir_all(w.ws.join(path).parent().unwrap()).unwrap();
                fs::rename(w.ws.join(old), w.ws.join(path)).unwrap();
            }
        }
    }
    let message = "state".to_owned();
    let cp = checkpoint(
        &w.ws_ref(),
        &w.base,
        None,
        CheckpointReason::Manual { message },
    );
    Overlay::from_checkpoint(&cp.unwrap().checkpoint)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    File(String),
    Exec(String),
    Link(PathBuf),
}

/// Every file under `dir`, and no directory without one.
fn tree(dir: &Path) -> BTreeMap<String, Node> {
    let mut out = BTreeMap::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let mut empty = true;
        for e in fs::read_dir(dir.join(&rel)).unwrap().flatten() {
            empty = false;
            let at = rel.join(e.file_name());
            let md = fs::symlink_metadata(e.path()).unwrap();
            let node = if md.is_dir() {
                stack.push(at);
                continue;
            } else if md.file_type().is_symlink() {
                Node::Link(fs::read_link(e.path()).unwrap())
            } else {
                let text = String::from_utf8_lossy(&fs::read(e.path()).unwrap()).into_owned();
                if md.permissions().mode() & 0o100 != 0 {
                    Node::Exec(text)
                } else {
                    Node::File(text)
                }
            };
            out.insert(at.to_str().unwrap().to_owned(), node);
        }
        assert!(
            !empty || rel == PathBuf::new(),
            "{} is empty",
            rel.display()
        );
    }
    out
}

/// A clone of the base with each of `overlays` put on it.
fn build(w: &World, overlays: &[&Overlay]) -> BTreeMap<String, Node> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!("built-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let dst = w.root.join("sessions/s-ovrlayaa").join(name);
    strata_apfs::clone_tree(&w.base.dir, &dst).unwrap();
    for o in overlays {
        project(&w.store, o, &dst).unwrap();
    }
    tree(&dst)
}

fn merge(w: &World, [from, ours, theirs]: [&Overlay; 3]) -> Merge {
    let state = |overlay| MergeState {
        overlay,
        blobs: &w.store,
    };
    let input = MergeInput {
        base: &w.base,
        from: state(from),
        ours: state(ours),
        theirs: state(theirs),
    };
    let options = MergeOptions::for_base(&w.base, false).unwrap();
    let merge = merge_states(&input, &options).unwrap();
    merge.overlay.validate().unwrap();
    merge
}

/// A merge that needs no decision, and the tree it makes.
fn clean(w: &World, states: [&Overlay; 3]) -> (Merge, BTreeMap<String, Node>) {
    let m = merge(w, states);
    assert_eq!(m.conflicts, []);
    let made = build(w, &[states[1], &m.apply]);
    assert_eq!(made, build(w, &[&m.overlay]));
    (m, made)
}

/// The one conflict of a merge.
fn conflict(w: &World, states: [&Overlay; 3]) -> MergeConflict {
    let mut found = merge(w, states).conflicts;
    assert_eq!(found.len(), 1, "{found:#?}");
    found.remove(0)
}

fn paths(o: &Overlay) -> Vec<&str> {
    o.entries.iter().map(|e| e.path.as_str()).collect()
}

fn some(p: &str) -> Option<RepoPath> {
    Some(rp(p))
}

fn text(bytes: &[u8]) -> Node {
    Node::File(String::from_utf8(bytes.to_vec()).unwrap())
}

// ---------------------------------------------------------------- one side

#[test]
fn only_what_theirs_did_since_the_start_comes_over() {
    let w = world();
    let mine = lines(20, &[(2, "unpublished")]);
    // The work both start from: an edit, a new file and a deletion.
    let start = [
        ("a.txt", Has(&mine)),
        ("notes.md", Has(b"todo\n")),
        ("dir/y.txt", Gone),
    ];
    let from = state(&w, &start);
    // Ours goes on: one more new file, and `a.txt` is back to the base.
    let ours = state(
        &w,
        &[
            ("notes.md", Has(b"todo\n")),
            ("dir/y.txt", Gone),
            ("ours.txt", Has(b"ours\n")),
        ],
    );
    // Theirs has no `notes.md` any more, nor anything in `dir`.
    let theirs = state(
        &w,
        &[
            ("a.txt", Has(&mine)),
            ("dir", Gone),
            ("new/deep/file.txt", Has(b"new\n")),
            ("run.sh", Has(b"plain now\n")),
            ("link", Links("b.txt")),
        ],
    );
    let (m, made) = clean(&w, [&from, &ours, &theirs]);

    // `a.txt` differs between the two sides, and theirs never touched it.
    let mut touched = paths(&m.apply);
    touched.sort();
    let want = [
        "dir/x.txt",
        "link",
        "new/deep/file.txt",
        "notes.md",
        "run.sh",
    ];
    assert_eq!(touched, want);
    assert_eq!(made["a.txt"], text(&lines(20, &[])));
    assert_eq!(made["ours.txt"], text(b"ours\n"));
    assert_eq!(made["new/deep/file.txt"], text(b"new\n"));
    assert_eq!(made["link"], Node::Link("b.txt".into()));
    assert!(!made.contains_key("notes.md"));
    assert!(!made.keys().any(|p| p.starts_with("dir/")));
    assert_eq!((m.merged, m.lww), (vec![], vec![]));
}

#[test]
fn nothing_new_changes_nothing() {
    let w = world();
    let from = state(&w, &[("a.txt", Has(b"start\n"))]);
    let ours = state(&w, &[("b.txt", Has(b"ours\n")), ("a.txt", Gone)]);
    let (m, _) = clean(&w, [&from, &ours, &from]);
    assert_eq!((paths(&m.apply), m.overlay), (vec![], ours));
}

/// Theirs took back what the start had changed. That content is in no
/// checkpoint, only in the base.
#[test]
fn going_back_to_the_base_is_a_change_too() {
    let w = world();
    let from = state(&w, &[("b.txt", Has(b"start\n")), ("dir/x.txt", Gone)]);
    let theirs = state(&w, &[]);
    let (m, made) = clean(&w, [&from, &from, &theirs]);
    assert_eq!(paths(&m.overlay), Vec::<&str>::new());
    assert_eq!(made["b.txt"], text(&lines(20, &[(1, "this is b")])));
    assert_eq!(made["dir/x.txt"], text(b"x\n"));
}

// ---------------------------------------------------------------- both sides

#[test]
fn different_lines_of_one_file_go_together() {
    let w = world();
    let from = state(&w, &[("a.txt", Has(&lines(20, &[(10, "start")])))]);
    let ours = state(
        &w,
        &[(
            "a.txt",
            Has(&lines(20, &[(10, "start"), (2, "ours"), (15, "same")])),
        )],
    );
    let theirs = state(
        &w,
        &[(
            "a.txt",
            Has(&lines(20, &[(10, "start"), (18, "theirs"), (15, "same")])),
        )],
    );
    let (m, made) = clean(&w, [&from, &ours, &theirs]);
    let want = lines(
        20,
        &[(10, "start"), (2, "ours"), (18, "theirs"), (15, "same")],
    );
    assert_eq!(made["a.txt"], text(&want));
    assert_eq!(m.merged, [rp("a.txt")]);

    // The other way round it is the same file.
    let (_, turned) = clean(&w, [&from, &theirs, &ours]);
    assert_eq!(turned["a.txt"], made["a.txt"]);
}

#[test]
fn the_same_line_is_a_conflict_with_both_versions() {
    let w = world();
    let from = state(&w, &[]);
    let ours = state(
        &w,
        &[
            ("a.txt", Has(&lines(20, &[(5, "ours")]))),
            ("ours.txt", Has(b"kept\n")),
        ],
    );
    let theirs = state(
        &w,
        &[
            ("a.txt", Has(&lines(20, &[(5, "theirs"), (6, "more")]))),
            ("theirs.txt", Has(b"new\n")),
        ],
    );
    let c = conflict(&w, [&from, &ours, &theirs]);
    assert_eq!(
        (c.path.as_str(), c.kind),
        ("a.txt", MergeConflictKind::Text)
    );
    assert_eq!((c.ours_path, c.theirs_path), (some("a.txt"), some("a.txt")));
    let blob = |b: &[u8]| Some(blake3_hex(b).try_into().unwrap());
    assert_eq!(c.base, blob(&lines(20, &[])));
    assert_eq!(c.ours, blob(&lines(20, &[(5, "ours")])));
    assert_eq!(c.theirs, blob(&lines(20, &[(5, "theirs"), (6, "more")])));
    let [hunk] = &c.hunks[..] else {
        panic!("{:?}", c.hunks)
    };
    assert_eq!(
        (hunk.base_start, hunk.ours_start, hunk.theirs_start),
        (5, 5, 5)
    );
    assert_eq!(hunk.base, "line 5\nline 6\n");
    assert_eq!(hunk.ours, "ours\nline 6\n");
    assert_eq!(hunk.theirs, "theirs\nmore\n");
}

#[test]
fn the_same_change_on_both_sides_is_no_conflict() {
    let w = world();
    let from = state(&w, &[]);
    let both = [
        ("a.txt", Has(b"same\n")),
        ("new.txt", Has(b"new\n")),
        ("dir/x.txt", Gone),
        ("moved.txt", Was("b.txt")),
    ];
    let ours = state(&w, &both);
    let (m, _) = clean(&w, [&from, &ours, &ours]);
    assert_eq!((paths(&m.apply), m.overlay), (vec![], ours));
}

#[test]
fn a_mode_and_a_content_change_go_together() {
    let w = world();
    let from = state(&w, &[]);
    let ours = state(&w, &[("a.txt", Runs(&lines(20, &[])))]);
    let theirs = state(&w, &[("a.txt", Has(&lines(20, &[(3, "theirs")])))]);
    let want = Node::Exec(String::from_utf8(lines(20, &[(3, "theirs")])).unwrap());
    for sides in [[&from, &ours, &theirs], [&from, &theirs, &ours]] {
        let (_, made) = clean(&w, sides);
        assert_eq!(made["a.txt"], want);
    }
}

#[test]
fn what_is_no_text_needs_a_decision() {
    let w = world();
    let from = state(&w, &[]);
    let big = |last: &str| {
        let mut b = vec![b'x'; strata_overlay::MERGE_MAX_BYTES as usize];
        b.extend(last.as_bytes());
        b
    };
    let (big_ours, big_theirs) = (big("\nours\n"), big("\ntheirs\n"));
    let cases = [
        (
            "data.bin",
            Has(b"\0two"),
            Has(b"\0three"),
            MergeConflictKind::Binary,
        ),
        (
            "a.txt",
            Has(&big_ours),
            Has(&big_theirs),
            MergeConflictKind::TooLarge,
        ),
        (
            "link",
            Links("b.txt"),
            Links("run.sh"),
            MergeConflictKind::Type,
        ),
        (
            "a.txt",
            Has(b"ours\n"),
            Links("b.txt"),
            MergeConflictKind::Type,
        ),
    ];
    for (path, a, b, kind) in cases {
        let ours = state(&w, &[(path, a)]);
        let theirs = state(&w, &[(path, b)]);
        let c = conflict(&w, [&from, &ours, &theirs]);
        assert_eq!((c.path.as_str(), c.kind), (path, kind));
        assert_eq!(c.hunks, []);
    }
}

/// `.strata/lww` of the base: the side that is brought in is the last writer.
#[test]
fn the_last_writer_wins_where_the_repo_says_so() {
    let w = world();
    let from = state(&w, &[]);
    let ours = state(&w, &[("yarn.lock", Has(b"ours\n"))]);
    let theirs = state(&w, &[("yarn.lock", Has(b"theirs\n"))]);
    let (m, made) = clean(&w, [&from, &ours, &theirs]);
    assert_eq!(m.lww, [rp("yarn.lock")]);
    assert_eq!(made["yarn.lock"], text(b"theirs\n"));
}

// ---------------------------------------------------------------- new and gone files

#[test]
fn a_deletion_against_a_change_names_the_change() {
    let w = world();
    let from = state(&w, &[]);
    let gone = state(&w, &[("a.txt", Gone)]);
    let changed = state(&w, &[("a.txt", Has(&lines(20, &[(4, "changed")])))]);

    let c = conflict(&w, [&from, &changed, &gone]);
    assert_eq!(c.kind, MergeConflictKind::DeleteModify);
    assert_eq!((c.ours_path, c.theirs_path), (some("a.txt"), None));
    let [h] = &c.hunks[..] else {
        panic!("{:?}", c.hunks)
    };
    assert_eq!(
        (h.base.as_str(), h.ours.as_str()),
        ("line 4\n", "changed\n")
    );
    assert_eq!(h.theirs, "");

    let c = conflict(&w, [&from, &gone, &changed]);
    assert_eq!(c.kind, MergeConflictKind::DeleteModify);
    assert_eq!((c.ours_path, c.theirs_path), (None, some("a.txt")));
    assert_eq!(
        (c.hunks[0].ours.as_str(), c.hunks[0].theirs.as_str()),
        ("", "changed\n")
    );
}

#[test]
fn two_new_files_of_one_name_are_compared() {
    let w = world();
    let from = state(&w, &[]);
    let ours = state(&w, &[("new.txt", Has(b"head\nours\ntail\n"))]);
    let theirs = state(&w, &[("new.txt", Has(b"head\ntheirs\ntail\n"))]);
    let c = conflict(&w, [&from, &ours, &theirs]);
    assert_eq!((c.kind, c.base), (MergeConflictKind::AddAdd, None));
    let [h] = &c.hunks[..] else {
        panic!("{:?}", c.hunks)
    };
    assert_eq!((h.ours_start, h.theirs_start), (2, 2));
    assert_eq!((h.ours.as_str(), h.theirs.as_str()), ("ours\n", "theirs\n"));
}

#[test]
fn a_file_and_a_directory_of_one_name_do_not_fit() {
    let w = world();
    let from = state(&w, &[]);
    let file = state(&w, &[("thing", Has(b"file\n"))]);
    let dir = state(&w, &[("thing/inner.txt", Has(b"inner\n"))]);
    let c = conflict(&w, [&from, &file, &dir]);
    assert_eq!(c.kind, MergeConflictKind::FileDirectory);
    assert_eq!(
        (c.ours_path, c.theirs_path),
        (some("thing"), some("thing/inner.txt"))
    );
    let c = conflict(&w, [&from, &dir, &file]);
    assert_eq!(c.kind, MergeConflictKind::FileDirectory);
    assert_eq!(
        (c.ours_path, c.theirs_path),
        (some("thing/inner.txt"), some("thing"))
    );

    // One side alone may turn a directory of the start into a file.
    let turned = state(
        &w,
        &[
            ("dir/x.txt", Gone),
            ("dir/y.txt", Gone),
            ("dir", Gone),
            ("dir", Has(b"now a file\n")),
        ],
    );
    let ours = state(&w, &[("a.txt", Has(b"ours\n"))]);
    let (_, made) = clean(&w, [&from, &ours, &turned]);
    assert_eq!(made["dir"], text(b"now a file\n"));
    // Not while the other side still puts something into it.
    let ours = state(&w, &[("dir/z.txt", Has(b"z\n"))]);
    let c = conflict(&w, [&from, &ours, &turned]);
    assert_eq!(c.kind, MergeConflictKind::FileDirectory);
}

#[test]
fn names_that_differ_in_case_do_not_fit() {
    let w = world();
    let from = state(&w, &[]);
    let ours = state(&w, &[("Notes/One.md", Has(b"ours\n"))]);
    let theirs = state(&w, &[("notes/two.md", Has(b"theirs\n"))]);
    let c = conflict(&w, [&from, &ours, &theirs]);
    assert_eq!(c.kind, MergeConflictKind::CaseFold);
    assert_eq!(
        (c.ours_path, c.theirs_path),
        (some("Notes/One.md"), some("notes/two.md"))
    );
}

// ---------------------------------------------------------------- renames

#[test]
fn a_change_follows_the_file_to_its_new_name() {
    let w = world();
    let from = state(&w, &[]);
    let moved = state(&w, &[("sub/moved.txt", Was("a.txt"))]);
    let changed = state(&w, &[("a.txt", Has(&lines(20, &[(4, "changed")])))]);
    for sides in [[&from, &moved, &changed], [&from, &changed, &moved]] {
        let (m, made) = clean(&w, sides);
        assert_eq!(made["sub/moved.txt"], text(&lines(20, &[(4, "changed")])));
        assert!(!made.contains_key("a.txt"));
        assert_eq!(m.merged, [rp("sub/moved.txt")]);
    }
}

#[test]
fn a_rename_by_both_sides() {
    let w = world();
    let from = state(&w, &[]);
    let one = state(&w, &[("one.txt", Was("a.txt"))]);
    let two = state(&w, &[("two.txt", Was("a.txt"))]);
    let (m, _) = clean(&w, [&from, &one, &one]);
    assert_eq!(paths(&m.apply), Vec::<&str>::new());

    let c = conflict(&w, [&from, &one, &two]);
    assert_eq!(
        (c.path.as_str(), c.kind),
        ("a.txt", MergeConflictKind::RenameRename)
    );
    assert_eq!(
        (c.ours_path, c.theirs_path),
        (some("one.txt"), some("two.txt"))
    );
}

#[test]
fn a_rename_against_a_deletion() {
    let w = world();
    let from = state(&w, &[]);
    let moved = state(&w, &[("moved.txt", Was("a.txt"))]);
    let gone = state(&w, &[("a.txt", Gone)]);
    let c = conflict(&w, [&from, &moved, &gone]);
    assert_eq!(
        (c.path.as_str(), c.kind),
        ("a.txt", MergeConflictKind::RenameDelete)
    );
    assert_eq!((c.ours_path, c.theirs_path), (some("moved.txt"), None));
    let c = conflict(&w, [&from, &gone, &moved]);
    assert_eq!(c.kind, MergeConflictKind::RenameDelete);
    assert_eq!((c.ours_path, c.theirs_path), (None, some("moved.txt")));
}

/// A change follows only when it is clear which file it is about, and only to
/// a name that is free.
#[test]
fn a_rename_that_a_change_cannot_follow() {
    let w = World::with(|m| {
        put(m, "a.txt", &lines(20, &[]));
        put(m, "twin.txt", &lines(20, &[]));
    });
    let from = state(&w, &[]);
    let changed = lines(20, &[(4, "changed")]);

    let theirs = state(&w, &[("new.txt", Was("a.txt"))]);
    let ours = state(&w, &[("a.txt", Has(&changed)), ("new.txt", Has(b"mine\n"))]);
    let c = conflict(&w, [&from, &ours, &theirs]);
    assert_eq!(
        (c.path.as_str(), c.kind),
        ("a.txt", MergeConflictKind::RenameModify)
    );
    assert_eq!(
        (c.ours_path, c.theirs_path),
        (some("a.txt"), some("new.txt"))
    );
    assert_eq!(c.hunks[0].ours, "changed\n");

    // Both twins were moved, so either could be the changed one.
    let theirs = state(
        &w,
        &[("one.txt", Was("a.txt")), ("two.txt", Was("twin.txt"))],
    );
    let ours = state(&w, &[("a.txt", Has(&changed))]);
    let c = conflict(&w, [&from, &ours, &theirs]);
    assert_eq!(
        (c.path.as_str(), c.kind),
        ("a.txt", MergeConflictKind::RenameModify)
    );
}

/// With two files of one content, the sides can differ in which of them became
/// the new one. The files they come to are what counts.
#[test]
fn twins_that_both_sides_moved_are_no_conflict() {
    let w = World::with(|m| {
        put(m, "a.txt", &lines(20, &[]));
        put(m, "twin.txt", &lines(20, &[]));
    });
    let from = state(&w, &[]);
    let both = state(&w, &[("new.txt", Was("a.txt")), ("twin.txt", Gone)]);
    for old in ["a.txt", "twin.txt"] {
        let one = state(&w, &[("new.txt", Was(old))]);
        for sides in [[&from, &both, &one], [&from, &one, &both]] {
            let (_, made) = clean(&w, sides);
            assert_eq!(made.keys().collect::<Vec<_>>(), ["new.txt"], "{old}");
        }
    }
}

/// A side that moved a file and has a copy of it has two new files with one
/// content. Which of them counts as the moved one depends on their names.
#[test]
fn a_copy_beside_the_moved_file_is_no_conflict() {
    let w = world();
    let from = state(&w, &[]);
    let moved = state(&w, &[("m.txt", Was("a.txt"))]);
    for copy in ["copy.txt", "z.txt"] {
        let same = lines(20, &[]);
        let copied = state(&w, &[("m.txt", Was("a.txt")), (copy, Has(&same))]);
        for sides in [[&from, &moved, &copied], [&from, &copied, &moved]] {
            let (_, made) = clean(&w, sides);
            assert_eq!(made.get("a.txt"), None, "{copy}");
            for there in ["m.txt", copy] {
                assert_eq!(made.get(there), Some(&text(&same)), "{copy}: {there}");
            }
        }
    }
}

/// The same names, but the second one is another file that this side moved. So
/// the other side did something else with one of the two.
#[test]
fn a_twin_beside_the_moved_file_is_no_copy() {
    let w = World::with(|m| {
        put(m, "a.txt", &lines(20, &[]));
        put(m, "twin.txt", &lines(20, &[]));
    });
    let from = state(&w, &[]);
    let both_to = |one, other| state(&w, &[(one, Was("a.txt")), (other, Was("twin.txt"))]);
    let both = both_to("k.txt", "m.txt");
    let one = state(&w, &[("m.txt", Was("a.txt")), ("twin.txt", Gone)]);
    let elsewhere = both_to("m.txt", "n.txt");
    let cases: [(_, &[&str]); 2] = [(&one, &["a.txt"]), (&elsewhere, &["a.txt", "twin.txt"])];
    for (other, paths) in cases {
        for sides in [[&from, &both, other], [&from, other, &both]] {
            let found = merge(&w, sides).conflicts;
            let found: Vec<_> = found.iter().map(|c| (c.path.as_str(), c.kind)).collect();
            let wanted = paths.iter().map(|p| (*p, MergeConflictKind::RenameRename));
            assert_eq!(found, wanted.collect::<Vec<_>>());
        }
    }
}

/// A file that is equal to the one that is gone, and only runs now, was there
/// before. Nobody moved the other one to it.
#[test]
fn a_file_with_a_new_mode_is_not_the_one_that_is_gone() {
    let script = lines(20, &[]);
    let w = World::with(|m| {
        put(m, "a.sh", &script);
        put(m, "m.sh", &script);
    });
    let edited = lines(20, &[(3, "edited")]);
    let from = state(&w, &[]);
    let gone = state(&w, &[("a.sh", Gone), ("m.sh", Runs(&script))]);
    let moved = state(&w, &[("k.sh", Was("a.sh")), ("m.sh", Runs(&script))]);
    let changed = state(&w, &[("a.sh", Has(&edited))]);
    for (other, kind) in [
        (&moved, MergeConflictKind::RenameDelete),
        (&changed, MergeConflictKind::DeleteModify),
    ] {
        for sides in [[&from, &gone, other], [&from, other, &gone]] {
            let found = conflict(&w, sides);
            assert_eq!((found.path.as_str(), found.kind), ("a.sh", kind));
        }
    }

    // Where the file really went, its change goes too.
    let also = state(&w, &[("z.sh", Was("a.sh")), ("m.sh", Runs(&script))]);
    for sides in [[&from, &also, &changed], [&from, &changed, &also]] {
        let (_, made) = clean(&w, sides);
        assert_eq!(made.get("a.sh"), None);
        assert_eq!(made.get("z.sh"), Some(&text(&edited)));
        assert_eq!(
            made["m.sh"],
            Node::Exec(String::from_utf8(script.clone()).unwrap())
        );
    }
}

/// Two empty files being equal says nothing about one being the other.
#[test]
fn empty_files_are_not_renamed() {
    let w = world();
    let from = state(&w, &[]);
    let ours = state(&w, &[("empty", Has(b"filled\n"))]);
    let theirs = state(&w, &[("empty", Gone), ("other", Has(b""))]);
    let found = merge(&w, [&from, &ours, &theirs]).conflicts;
    let kinds: Vec<_> = found.iter().map(|c| (c.path.as_str(), c.kind)).collect();
    assert_eq!(kinds, [("empty", MergeConflictKind::DeleteModify)]);
}

// ---------------------------------------------------------------- the rest

/// A new file that is staged stays that, on whichever side it was.
#[test]
fn staged_files_stay_staged() {
    let w = world();
    let from = state(&w, &[]);
    let add = |name: &str| {
        w.write(name, b"staged\n");
        w.git_ok(&w.ws, &["add", name]);
        let message = name.to_owned();
        let reason = CheckpointReason::Manual { message };
        let cp = checkpoint(&w.ws_ref(), &w.base, None, reason).unwrap();
        w.git_ok(&w.ws, &["reset", "-q"]);
        w.remove(name);
        Overlay::from_checkpoint(&cp.checkpoint)
    };
    let (ours, theirs) = (add("ours.txt"), add("theirs.txt"));
    let (m, _) = clean(&w, [&from, &ours, &theirs]);
    for p in ["ours.txt", "theirs.txt"] {
        let e = m.overlay.get(&rp(p)).unwrap();
        assert!(matches!(e.kind, EntryKind::Added { .. }), "{e:?}");
    }
}

/// Only looking: the content is read from the workspaces, and what the merge
/// makes goes nowhere.
#[test]
fn a_preview_stores_nothing() {
    let w = world();
    let from = state(&w, &[]);
    let edit = |at, s| lines(20, &[(at, s)]);
    let theirs = state(&w, &[("a.txt", Has(&edit(18, "theirs")))]);
    w.write("a.txt", &edit(2, "ours"));
    let mut tracker = strata_overlay::Tracker::new(&w.ws, strata_overlay::DEFAULT_DIRTY_CAPACITY);
    let ours = strata_overlay::compute(&w.ws_ref(), &w.base, &mut tracker, None);
    let ours = ours.unwrap().overlay;

    let before = w.store_files();
    let blobs = PreviewBlobs::new(&w.store, &w.ws, &ours);
    let stored = |overlay| MergeState {
        overlay,
        blobs: &w.store,
    };
    let input = MergeInput {
        base: &w.base,
        from: stored(&from),
        ours: MergeState {
            overlay: &ours,
            blobs: &blobs,
        },
        theirs: stored(&theirs),
    };
    let options = MergeOptions::for_base(&w.base, false).unwrap();
    let m = merge_states(&input, &options).unwrap();
    assert_eq!((m.conflicts, m.merged), (vec![], vec![rp("a.txt")]));
    assert_eq!(w.store_files(), before);
}

#[test]
fn states_of_another_tree_are_refused() {
    let w = world();
    let from = state(&w, &[]);
    let (next, _) = w.next_base(|m| put(m, "a.txt", b"moved on\n"));
    let other = Overlay {
        base: next.r#gen,
        entries: Vec::new(),
    };
    let state = |overlay| MergeState {
        overlay,
        blobs: &w.store,
    };
    let input = MergeInput {
        base: &w.base,
        from: state(&from),
        ours: state(&other),
        theirs: state(&from),
    };
    let e = merge_states(&input, &MergeOptions::default()).unwrap_err();
    assert_eq!(e.code, Code::InvalidInput);
    assert_eq!(e.detail.unwrap()["reason"], "base_mismatch");
}

#[test]
fn changes_of_a_state_are_counted_against_its_start() {
    let w = world();
    let from = state(
        &w,
        &[("a.txt", Has(b"1\n2\n3\n")), ("start.txt", Has(b"start\n"))],
    );
    let to = state(
        &w,
        &[
            ("a.txt", Has(b"1\ntwo\n3\n4\n")),
            ("renamed.txt", Has(b"start\n")),
            ("new.txt", Has(b"a\nb\n")),
            ("data.bin", Has(b"\0two")),
            ("dir/x.txt", Gone),
        ],
    );
    let state = |overlay| MergeState {
        overlay,
        blobs: &w.store,
    };
    let options = MergeOptions::for_base(&w.base, false).unwrap();
    let changes = state_changes(&w.base, state(&from), state(&to), &options).unwrap();
    let lines: BTreeMap<&str, Option<(usize, usize)>> = changes
        .iter()
        .map(|c| (c.entry.path.as_str(), c.lines.map(|l| (l.added, l.removed))))
        .collect();
    let want = [
        ("a.txt", Some((2, 1))),
        ("data.bin", None),
        ("dir/x.txt", Some((0, 1))),
        ("new.txt", Some((2, 0))),
        ("renamed.txt", Some((0, 0))),
    ];
    assert_eq!(lines, want.into_iter().collect());
    let renamed = changes.iter().find(|c| c.entry.path == rp("renamed.txt"));
    let kind = &renamed.unwrap().entry.kind;
    assert!(
        matches!(kind, EntryKind::Renamed { from, .. } if *from == rp("start.txt")),
        "{kind:?}"
    );
}
