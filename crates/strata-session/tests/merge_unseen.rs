//! Merges and what git does not list (session.md, "Merging a fork"): a file
//! that is only hidden is not deleted, and one that no checkpoint has is never
//! replaced.

mod support;

use std::fs;
use std::path::Path;

use strata_overlay::MergeConflictKind;
use strata_types::{Uncaptured, UncapturedKind};
use support::fork::files;
use support::merge::{Pair, changes, conflicts, project, seen};
use support::snap::{self, session, take, ws};
use support::*;

/// Another line in the ignore rules of a workspace.
fn ignore(ws: &Path, rule: &str) {
    let rules = ws.join(".gitignore");
    let now = fs::read_to_string(&rules).unwrap();
    fs::write(&rules, format!("{now}{rule}\n")).unwrap();
}

/// A parent with files that only a checkpoint knows, and a fork of it: two
/// notes, one in a directory of its own, and one git was told to add.
fn with_notes(fx: &Fx, s: &strata_session::Sessions<'_>) -> Pair {
    let parent = session(fx, s, &["tool"]);
    let ours = ws(fx, &parent, "tool");
    fx.sb.write(&ours, "notes/plan.md", b"the plan\n");
    fx.sb.write(&ours, "notes/other.md", b"something else\n");
    fx.sb.write(&ours, "lib/one.ts", b"one\n");
    fx.sb.write(&ours, "dist/forced.js", b"forced\n");
    fx.sb.git(&ours, &["add", "-f", "dist/forced.js"]);
    Pair::of(s, parent)
}

/// Every way to lose a file from the list without deleting it.
#[test]
fn a_file_the_fork_only_hides_is_not_deleted() {
    let fx = project();
    let s = fx.sessions();
    let pair = with_notes(&fx, &s);
    let (ours, theirs) = pair.both(&fx, "tool");
    ignore(&theirs, "notes/");
    fx.sb.git(&theirs.join("lib"), &["init", "-q"]);
    fx.sb
        .git(&theirs, &["rm", "-q", "--cached", "dist/forced.js"]);
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    // One of them is gone for good, and one is not what it was.
    fs::remove_file(theirs.join("notes/other.md")).unwrap();
    fs::write(theirs.join("lib/one.ts"), "changed, then hidden\n").unwrap();

    let dry = pair.dry_run(&s).unwrap();
    let made = fx.store().fork_of(&pair.fork).unwrap().unwrap();
    let start = s.fork_start(&made).unwrap();
    let now = take(&s, &snap::ask(&pair.fork)).unwrap();
    let compared = s.fork_now(&start, &now).unwrap();
    let work = s.work_since(&start, &compared.state).unwrap();
    let got = pair.merge(&s).unwrap();

    let want = [
        ".gitignore Modified",
        "notes/other.md Deleted",
        "src/new.ts Added",
    ];
    assert_eq!(changes(&dry, "tool"), want);
    assert_eq!(changes(&got, "tool"), want);
    let work = work[&fx.rn("tool")].files.iter();
    let work = work.map(|f| format!("{} {:?}", f.file.path, f.file.change));
    assert_eq!(work.collect::<Vec<_>>(), want);
    let now = files(&ours);
    assert_eq!(now["notes/plan.md"], "the plan\n");
    assert_eq!(now["lib/one.ts"], "one\n");
    assert_eq!(now["dist/forced.js"], "forced\n");
    assert!(!now.contains_key("notes/other.md"));
    let row = &got.repos[&fx.rn("tool")];
    assert_eq!(row.now_ignored, rps(&["notes/plan.md"]));
    let status = fx.sb.git(&ours, &["status", "--porcelain"]);
    assert!(status.contains("A  dist/forced.js"), "{status}");

    // The change that no checkpoint has is named, and is still in the fork.
    let changed = Uncaptured::of(UncapturedKind::Hidden, rps(&["lib/one.ts"])).unwrap();
    for left in [&dry.left_out, &got.left_out] {
        assert!(left[&fx.rn("tool")].contains(&changed), "{left:?}");
    }
    assert_eq!(compared.hidden[&fx.rn("tool")], changed);
    let there = fs::read_to_string(theirs.join("lib/one.ts")).unwrap();
    assert_eq!(there, "changed, then hidden\n");
}

/// The parent has the file. It is no deletion that the fork could disagree
/// with, and nothing that could be restored.
#[test]
fn a_file_the_parent_hides_is_in_the_way_of_a_change() {
    let fx = project();
    let s = fx.sessions();
    let pair = with_notes(&fx, &s);
    let (ours, theirs) = pair.both(&fx, "tool");
    ignore(&ours, "notes/");
    fs::write(theirs.join("notes/plan.md"), "a better plan\n").unwrap();
    let before = seen(&fx, &pair.parent);

    let got = pair.merge(&s).unwrap();
    let occupied = vec![("notes/plan.md".to_owned(), MergeConflictKind::Occupied)];
    assert_eq!(conflicts(&got, "tool"), occupied);
    assert_eq!(seen(&fx, &pair.parent), before);

    // Decided: the file is the same on both sides now.
    fs::write(ours.join("notes/plan.md"), "a better plan\n").unwrap();
    let got = pair.merge(&s).unwrap();
    assert_eq!(changes(&got, "tool"), ["notes/plan.md Added"]);
    let now = files(&ours);
    assert_eq!(now["notes/plan.md"], "a better plan\n");
    assert_eq!(now["notes/other.md"], "something else\n");
}

#[test]
fn what_no_checkpoint_has_is_never_replaced() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    for path in ["dist/keep.js", "dist/new.js"] {
        fx.sb.write(&theirs, path, b"ignored, but staged\n");
        fx.sb.git(&theirs, &["add", "-f", path]);
    }
    fx.sb.write(&ours, "dist/keep.js", b"built by the parent\n");
    let before = seen(&fx, &pair.parent);

    let got = pair.merge(&s).unwrap();

    let occupied = vec![("dist/keep.js".to_owned(), MergeConflictKind::Occupied)];
    assert_eq!(conflicts(&got, "tool"), occupied);
    assert_eq!(seen(&fx, &pair.parent), before);

    // Out of the way, both files come, and git tracks them there too.
    fs::remove_file(ours.join("dist/keep.js")).unwrap();
    let got = pair.merge(&s).unwrap();
    assert!(got.clean, "{got:?}");
    let status = fx.sb.git(&ours, &["status", "--porcelain"]);
    assert!(status.contains("A  dist/keep.js"), "{status}");
    assert!(status.contains("A  dist/new.js"), "{status}");
}

/// The same bytes under the same name are what the merge would write.
#[test]
fn an_equal_file_is_not_in_the_way() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    for ws in [&ours, &theirs] {
        fx.sb.write(ws, "dist/keep.js", b"built the same\n");
    }
    fx.sb.git(&theirs, &["add", "-f", "dist/keep.js"]);

    let got = pair.merge(&s).unwrap();

    assert_eq!(changes(&got, "tool"), ["dist/keep.js Added"]);
    let status = fx.sb.git(&ours, &["status", "--porcelain"]);
    assert!(status.contains("A  dist/keep.js"), "{status}");
}

/// A directory keeps its name for as long as anything is in it, and then the
/// files of the fork would not be where the fork has them.
#[test]
fn a_directory_in_another_case_needs_a_decision() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    if strata_apfs::volume_caps(&ours).unwrap().case_sensitive {
        return;
    }
    let ignored = "patches/dist/app.js";
    fx.sb.write(&ours, ignored, b"built by the parent\n");
    fs::rename(theirs.join("patches"), theirs.join("Patches")).unwrap();
    let before = seen(&fx, &pair.parent);

    let got = pair.merge(&s).unwrap();
    let kept = vec![(ignored.to_owned(), MergeConflictKind::CaseFold)];
    assert_eq!(conflicts(&got, "tool"), kept);
    let conflict = &got.repos[&fx.rn("tool")].conflicts[0];
    assert_eq!(conflict.ours_path, Some(rp(ignored)));
    assert_eq!(conflict.theirs_path, Some(rp("Patches/a.patch")));
    assert_eq!(seen(&fx, &pair.parent), before);

    // With nothing else in it, the directory gets the new name.
    fs::remove_dir_all(ours.join("patches/dist")).unwrap();
    let got = pair.merge(&s).unwrap();
    assert!(got.clean, "{got:?}");
    let names = support::merge::names(&ours);
    assert!(names.contains(&"Patches".to_owned()), "{names:?}");
    assert!(ours.join("Patches/a.patch").exists());
}

/// A volume keeps the spelling a name was made with, and takes a letter with an
/// accent and the letter followed by the accent for the same.
#[test]
fn a_name_that_is_spelled_with_other_bytes_is_the_same() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let ours = ws(&fx, &parent, "tool");
    fx.sb.write(&ours, "cafe\u{301}/menu.md", b"the menu\n");
    fx.sb
        .write(&ours, "dist/re\u{301}sume\u{301}.js", b"built the same\n");
    let pair = Pair::of(&s, parent);
    let theirs = ws(&fx, &pair.fork, "tool");
    fs::write(theirs.join("caf\u{e9}/prices.md"), "prices\n").unwrap();
    let built = "dist/r\u{e9}sum\u{e9}.js";
    fx.sb.write(&theirs, built, b"built the same\n");
    fx.sb.git(&theirs, &["add", "-f", built]);

    let got = pair.merge(&s).unwrap();

    assert!(got.clean, "{got:?}");
    let menu = fs::read_dir(ours.join("cafe\u{301}")).unwrap().count();
    assert_eq!(menu, 2);
}

/// Only the index knows such a file, and the merged workspace has a new one.
#[test]
fn a_file_the_parent_moved_out_of_sight_stays_listed() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    fs::create_dir(ours.join("dist")).unwrap();
    fx.sb.git(&ours, &["mv", "src/extra.ts", "dist/extra.ts"]);
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();

    let got = pair.merge(&s).unwrap();

    assert_eq!(changes(&got, "tool"), ["src/new.ts Added"]);
    assert!(got.repos[&fx.rn("tool")].now_ignored.is_empty(), "{got:?}");
    let status = fx.sb.git(&ours, &["status", "--porcelain"]);
    let listed = status.lines().any(|line| line == "A  dist/extra.ts");
    assert!(listed, "{status}");
}
