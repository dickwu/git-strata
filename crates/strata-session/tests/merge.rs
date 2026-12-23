//! Merging a fork into the session it was made from (session.md, "Merging a
//! fork"): what the fork did comes over, what the parent did stays, and where
//! both touched the same thing nothing is written.

mod support;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use strata_overlay::{
    MergeConflictKind, OverlayFault, RESTORE_TEMP_PREFIX, inject_fault, release_fault, wait_fault,
};
use strata_session::{MergeAsk, MergeSince, MergeTrackers, SessionState};
use strata_store::{MergeProgress, Seam, SnapshotState};
use strata_types::{CheckpointReason, Code, SessionId, StrataError};
use support::fork::files;
use support::merge::{
    Pair, advance, changes, conflicts, generation, names, project, restore, seen, text,
};
use support::snap::{self, session, ws};
use support::*;

fn chmod(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

fn mtime(p: &Path) -> (i64, i64) {
    let meta = fs::symlink_metadata(p).unwrap();
    (meta.mtime(), meta.mtime_nsec())
}

#[test]
fn a_merge_brings_what_the_fork_did_and_keeps_the_rest() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    // The parent went on, also where git does not look.
    fs::write(ours.join("src/index.ts"), "edited by the parent\n").unwrap();
    fs::write(ours.join("notes.md"), "a new file of the parent\n").unwrap();
    fs::remove_file(ours.join("src/extra.ts")).unwrap();
    fs::write(ours.join(".env"), "PARENT=1\n").unwrap();
    fx.sb.write(&ours, "dist/app.js", b"built by the parent\n");
    let patched = "node_modules/x/patched.js";
    fx.sb.write(&ours, patched, b"patched by hand\n");
    // The fork did one thing of every kind.
    let edited = text(&[(2, "so far"), (15, "by the fork")]);
    fs::write(theirs.join("src/a.txt"), edited).unwrap();
    fs::write(theirs.join("src/so_far.ts"), "further\n").unwrap();
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    fx.sb.git(&theirs, &["add", "src/new.ts"]);
    fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    let renamed = theirs.join("src/new_name.ts");
    fs::rename(theirs.join("src/old_name.ts"), renamed).unwrap();
    fs::set_permissions(theirs.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("src/a.txt", theirs.join("link")).unwrap();
    fs::write(theirs.join(".env"), "FORK=1\n").unwrap();
    fx.sb.write(&theirs, "dist/app.js", b"built by the fork\n");

    let (before, work) = (files(&ours), files(&theirs));
    let (main, was) = (fx.main_snap("tool"), generation(&fx, &pair.parent, "tool"));
    let written = mtime(&ours.join("notes.md"));
    let pins = fx.pins("tool");

    let got = pair.merge(&s).unwrap();

    let mut want = before;
    let brought = [
        "link",
        "run.sh",
        "src/a.txt",
        "src/new.ts",
        "src/new_name.ts",
        "src/so_far.ts",
    ];
    for path in brought {
        want.insert(path.into(), work[path].clone());
    }
    for path in ["src/gone.ts", "src/old_name.ts"] {
        want.remove(path);
    }
    assert_eq!(files(&ours), want);
    assert_eq!(
        fs::read_to_string(ours.join(patched)).unwrap(),
        "patched by hand\n"
    );
    assert_eq!(mtime(&ours.join("notes.md")), written, "not touched");

    // It says what it did.
    assert_eq!((got.clean, got.dry_run), (true, false));
    assert_eq!(
        changes(&got, "tool"),
        [
            "link Added",
            "run.sh Modified",
            "src/a.txt Modified",
            "src/gone.ts Deleted",
            "src/new.ts Added",
            "src/new_name.ts was src/old_name.ts",
            "src/so_far.ts Modified",
        ]
    );
    let row = &got.repos[&fx.rn("tool")];
    assert_eq!(row.since, MergeSince::Fork);
    assert_eq!((&row.merged, &row.lww), (&vec![], &vec![]));
    assert_eq!((&row.old_tree, got.warnings.len()), (&None, 0), "{got:?}");
    assert_eq!(got.repos.len(), 1, "an untracked sibling is not merged");

    // The workspace is a normal one, one generation on, with a checkpoint.
    assert!(generation(&fx, &pair.parent, "tool") > was);
    let status = s.status(&pair.parent).unwrap();
    assert_eq!(status.state, SessionState::Active);
    let status = fx.sb.git(&ours, &["status", "--porcelain"]);
    assert!(status.contains("A  src/new.ts"), "staged there: {status}");
    assert!(status.contains("?? link"), "untracked there: {status}");
    let after = fx.store().checkpoint(&pair.parent, row.after.unwrap());
    assert_eq!(after.unwrap().reason, CheckpointReason::merge(&pair.fork));
    assert_eq!(names(ours.parent().unwrap()), ["front", "tool"]);

    // The parent as it was stays protected, and nothing else is held on to.
    let open = snap::open_snapshots(&fx);
    let kept = open
        .iter()
        .find(|r| Some(&r.request.id) == got.snapshot.as_ref());
    let kept = kept.expect("the parent as it was");
    assert_eq!(kept.state, SnapshotState::Ready);
    assert_eq!(snap::repo(kept, "tool").checkpoint, row.before);
    assert_eq!(open.len(), 2, "and the one the fork was made of: {open:?}");
    let records = pair.records(&fx);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].state, MergeProgress::Done);
    assert_eq!(
        (Some(records[0].id), 1),
        (got.merge, records[0].repos.len())
    );

    // The fork is as it was, and so is the main checkout.
    assert_eq!(files(&theirs), work);
    assert_eq!(s.status(&pair.fork).unwrap().state, SessionState::Active);
    let main_now = fx.main_snap("tool");
    assert_eq!((&main.tree, &main.index), (&main_now.tree, &main_now.index));
    assert_eq!(fx.pins("tool"), pins);
}

#[test]
fn a_dry_run_says_what_a_merge_does_and_writes_nothing() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["front", "tool"]);
    for repo in ["front", "tool"] {
        let (ours, theirs) = pair.both(&fx, repo);
        let mine = text(&[(2, "so far"), (6, "by the parent")]);
        fs::write(ours.join("src/a.txt"), mine).unwrap();
        let its = text(&[(2, "so far"), (15, "by the fork")]);
        fs::write(theirs.join("src/a.txt"), its).unwrap();
        fs::write(theirs.join("package.json"), "{}\n").unwrap();
    }
    fs::remove_file(pair.both(&fx, "tool").1.join("src/gone.ts")).unwrap();
    let store = fx.store();
    let rows = || {
        let checkpoints = |id| store.checkpoints(id, None).unwrap().len();
        (
            checkpoints(&pair.parent),
            checkpoints(&pair.fork),
            store.snapshots(None, true).unwrap().len(),
            store.move_intents(&pair.parent).unwrap().len(),
            pair.records(&fx).len(),
            snapshot(&fx.root().join("store/blobs")).len(),
        )
    };
    let sessions = || (seen(&fx, &pair.parent), seen(&fx, &pair.fork));
    let (rows_before, before) = (rows(), sessions());

    let dry = pair.dry_run(&s).unwrap();

    assert_eq!(rows(), rows_before);
    assert_eq!(sessions(), before);
    assert_eq!((dry.clean, dry.dry_run), (true, true));
    assert_eq!((dry.merge, &dry.snapshot), (None, &None));
    let tool = [
        "package.json Modified",
        "src/a.txt Modified",
        "src/gone.ts Deleted",
    ];
    assert_eq!(changes(&dry, "front"), tool[..2]);
    assert_eq!(changes(&dry, "tool"), tool);
    let row = &dry.repos[&fx.rn("tool")];
    assert_eq!((row.fork_to, row.before, row.after), (None, None, None));
    assert_eq!(row.merged, rps(&["src/a.txt"]));
    assert_eq!(row.install_inputs, rps(&["package.json"]));

    // The merge itself comes to the same.
    let done = pair.merge(&s).unwrap();
    for (repo, dry) in &dry.repos {
        let done = &done.repos[repo];
        assert_eq!((&done.files, &done.merged), (&dry.files, &dry.merged));
        assert_eq!(done.install_inputs, dry.install_inputs);
        assert_eq!((done.since, done.fork_from), (dry.since, dry.fork_from));
        let merged = pair.both(&fx, repo.as_str()).0.join("src/a.txt");
        let both = [(2, "so far"), (6, "by the parent"), (15, "by the fork")];
        assert_eq!(fs::read_to_string(merged).unwrap(), text(&both));
    }
    assert_eq!(pair.dry_run(&s).unwrap().repos[&fx.rn("tool")].files, []);
}

#[test]
fn a_conflict_in_one_repo_writes_nothing_in_any() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["front", "tool"]);
    let fine = pair.both(&fx, "front").1;
    fs::write(fine.join("src/new.ts"), "comes over\n").unwrap();
    let (ours, theirs) = pair.both(&fx, "tool");
    let line = |to| text(&[(2, "so far"), (10, to)]);
    fs::write(ours.join("src/a.txt"), line("what the parent says")).unwrap();
    fs::write(theirs.join("src/a.txt"), line("what the fork says")).unwrap();
    let before = (seen(&fx, &pair.parent), seen(&fx, &pair.fork));
    let held = snap::open_snapshots(&fx);

    let got = pair.merge(&s).unwrap();

    assert!(!got.clean);
    assert_eq!((got.merge, &got.snapshot), (None, &None));
    assert_eq!((seen(&fx, &pair.parent), seen(&fx, &pair.fork)), before);
    assert_eq!(snap::open_snapshots(&fx), held, "nothing is held on to");
    assert_eq!(pair.records(&fx), []);
    assert_eq!(conflicts(&got, "front"), []);
    let found = &got.repos[&fx.rn("tool")].conflicts;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].path, rp("src/a.txt"));
    assert_eq!(found[0].kind, MergeConflictKind::Text);
    let hunk = &found[0].hunks[0];
    assert_eq!((found[0].hunks.len(), hunk.base.as_str()), (1, "line 10\n"));
    assert_eq!(hunk.ours, "what the parent says\n");
    assert_eq!(hunk.theirs, "what the fork says\n");
    let dry = pair.dry_run(&s).unwrap();
    assert_eq!(dry.repos[&fx.rn("tool")].conflicts, *found);

    // Decided: the file is the same on both sides now.
    for ws in [&ours, &theirs] {
        fs::write(ws.join("src/a.txt"), line("what both say")).unwrap();
    }
    let got = pair.merge(&s).unwrap();
    assert!(got.clean, "{got:?}");
    assert_eq!(changes(&got, "front"), ["src/new.ts Added"]);
    assert_eq!(changes(&got, "tool"), Vec::<String>::new());
    let now = fs::read_to_string(ours.join("src/a.txt")).unwrap();
    assert_eq!(now, line("what both say"));
}

#[test]
fn a_file_gone_on_one_side_and_changed_on_the_other_is_a_conflict() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let to = |ws: &Path, from: &str, to: &str| fs::rename(ws.join(from), ws.join(to)).unwrap();
    // Deleted here, changed there, and the reverse.
    fs::remove_file(ours.join("src/gone.ts")).unwrap();
    fs::write(theirs.join("src/gone.ts"), "needed after all\n").unwrap();
    fs::write(ours.join("src/extra.ts"), "needed after all\n").unwrap();
    fs::remove_file(theirs.join("src/extra.ts")).unwrap();
    // Two new names for one file, and a new name for a file that is gone.
    to(&ours, "src/old_name.ts", "src/parents_name.ts");
    to(&theirs, "src/old_name.ts", "src/forks_name.ts");
    to(&ours, "patches/a.patch", "patches/b.patch");
    fs::remove_file(theirs.join("patches/a.patch")).unwrap();
    let before = seen(&fx, &pair.parent);

    let got = pair.merge(&s).unwrap();

    use MergeConflictKind::{DeleteModify, RenameDelete, RenameRename};
    let want = [
        ("patches/a.patch", RenameDelete),
        ("src/extra.ts", DeleteModify),
        ("src/gone.ts", DeleteModify),
        ("src/old_name.ts", RenameRename),
    ];
    let want: Vec<_> = want.map(|(path, kind)| (path.to_owned(), kind)).into();
    assert_eq!(conflicts(&got, "tool"), want);
    let named = &got.repos[&fx.rn("tool")].conflicts;
    let gone = &named[2];
    assert_eq!((&gone.ours_path, &gone.ours), (&None, &None));
    assert_eq!(gone.theirs_path, Some(rp("src/gone.ts")));
    assert_eq!(gone.hunks[0].theirs, "needed after all\n");
    assert_eq!(named[3].ours_path, Some(rp("src/parents_name.ts")));
    assert_eq!(named[3].theirs_path, Some(rp("src/forks_name.ts")));
    assert_eq!(seen(&fx, &pair.parent), before);
}

/// An edit of the parent follows a file the fork renamed.
#[test]
fn an_edit_follows_a_renamed_file() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let was = |edits: &[(usize, &str)]| {
        let title = (1, "a file that gets another name");
        text(&[&[title], edits].concat())
    };
    fs::write(ours.join("src/old_name.ts"), was(&[(5, "by the parent")])).unwrap();
    fs::remove_file(theirs.join("src/old_name.ts")).unwrap();
    fs::write(theirs.join("src/new_name.ts"), was(&[])).unwrap();

    let got = pair.merge(&s).unwrap();

    assert!(got.clean, "{got:?}");
    let there = fs::read_to_string(ours.join("src/new_name.ts")).unwrap();
    assert_eq!(there, was(&[(5, "by the parent")]));
    assert!(!ours.join("src/old_name.ts").exists());
}

/// A checkpoint of the parent has the file that goes.
#[test]
fn a_file_can_take_the_place_of_another() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let renamed = files(&theirs)["src/old_name.ts"].clone();
    let over = theirs.join("src/extra.ts");
    fs::rename(theirs.join("src/old_name.ts"), over).unwrap();

    let got = pair.merge(&s).unwrap();

    assert!(got.clean, "{got:?}");
    let now = files(&ours);
    assert_eq!(now["src/extra.ts"], renamed);
    assert!(!now.contains_key("src/old_name.ts"));
}

#[test]
fn the_next_merge_brings_only_what_is_new() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let line = |to| text(&[(2, "so far"), (15, to)]);
    fs::write(theirs.join("src/a.txt"), line("by the fork")).unwrap();
    fs::write(theirs.join("src/first.ts"), "first\n").unwrap();
    let first = pair.merge(&s).unwrap();

    // The parent works on what came, and the fork goes on elsewhere.
    fs::write(ours.join("src/a.txt"), line("better, by the parent")).unwrap();
    fs::remove_file(ours.join("src/first.ts")).unwrap();
    fs::write(theirs.join("src/second.ts"), "second\n").unwrap();
    let second = pair.merge(&s).unwrap();

    assert_eq!(changes(&second, "tool"), ["src/second.ts Added"]);
    let (first, second) = (&first.repos[&fx.rn("tool")], &second.repos[&fx.rn("tool")]);
    assert_eq!(second.since, MergeSince::Merge);
    assert_eq!(Some(second.fork_from), first.fork_to);
    let now = files(&ours);
    assert_eq!(now["src/a.txt"], line("better, by the parent"));
    assert!(!now.contains_key("src/first.ts"));
    assert_eq!(now["src/second.ts"], "second\n");
    assert_eq!(pair.records(&fx).len(), 2);
}

#[test]
fn a_merge_can_be_taken_back_and_made_again() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    let before = files(&ours);
    let first = pair.merge(&s).unwrap();
    let after = files(&ours);
    assert_ne!(after, before);

    let back_to = first.repos[&fx.rn("tool")].before.unwrap();
    restore(&fx, &pair.parent, "tool", back_to, None).unwrap();
    assert_eq!(files(&ours), before);

    // Measured from the last merge there would be nothing to bring.
    let again = pair.merge(&s).unwrap();
    assert_eq!(again.repos[&fx.rn("tool")].since, MergeSince::Fork);
    assert_eq!(files(&ours), after);
}

/// A restore to a state that has the merge returns it, with what the parent had
/// undone of it by then. One that stops on the way there does not.
#[test]
fn a_merge_that_a_restore_brings_back_counts_again() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let tool = fx.rn("tool");
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    let before = pair.merge(&s).unwrap().repos[&tool].before.unwrap();
    fs::remove_file(ours.join("src/new.ts")).unwrap();
    let merged = files(&ours);
    let to = |target| restore(&fx, &pair.parent, "tool", target, None);
    let in_effect = || pair.records(&fx)[0].repos[&tool].in_effect();

    let with_merge = to(before).unwrap().before;
    assert!(!in_effect());
    chmod(&ours.join("src"), 0o555);
    let e = to(with_merge).unwrap_err();
    chmod(&ours.join("src"), 0o755);
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    assert!(!in_effect(), "it is not back yet");

    assert_eq!(to(with_merge).unwrap().unrecorded, None);
    assert!(in_effect());
    assert_eq!(files(&ours), merged);
    let again = pair.merge(&s).unwrap();
    assert_eq!(again.repos[&tool].since, MergeSince::Merge);
    assert_eq!(files(&ours), merged, "what was undone stays undone");
}

/// A restore that fails before it changes the first file takes no merge back.
#[test]
fn a_restore_that_changed_nothing_leaves_the_merge() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let tool = fx.rn("tool");
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    let before = pair.merge(&s).unwrap().repos[&tool].before.unwrap();
    let merged = files(&ours);
    let back = || restore(&fx, &pair.parent, "tool", before, None);
    let in_effect = || pair.records(&fx)[0].repos[&tool].in_effect();
    let root = ours.parent().unwrap();

    // It cannot make the directory it works in.
    chmod(root, 0o555);
    let refused = back().unwrap_err();
    chmod(root, 0o755);
    assert_ne!(refused.code, Code::Unknown, "{refused:?}");
    assert!(in_effect());

    // It cannot put the files there that it needs.
    let at_work = root.join(format!("{RESTORE_TEMP_PREFIX}tool"));
    inject_fault(&ours, OverlayFault::PauseAfterPlan);
    let stopped = std::thread::scope(|scope| {
        let back = scope.spawn(back);
        assert!(wait_fault(&ours).is_some());
        chmod(&at_work, 0o500);
        release_fault(&ours);
        back.join().unwrap().unwrap_err()
    });
    chmod(&at_work, 0o700);
    assert_eq!(stopped.code, Code::Unknown, "{stopped:?}");
    assert_eq!(files(&ours), merged);
    assert!(in_effect());

    back().unwrap();
    assert!(!in_effect());
}

/// The files count, and whoever asked learns what the store does not know.
#[test]
fn a_restore_that_cannot_record_the_merge_it_returned_says_so() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    let before = pair.merge(&s).unwrap().repos[&fx.rn("tool")].before;
    let merged = files(&ours);
    let to = |target| restore(&fx, &pair.parent, "tool", target, None);
    let with_merge = to(before.unwrap()).unwrap().before;

    // What the store writes next is the note after the last file.
    inject_fault(&ours, OverlayFault::PauseInApply { after: 1 });
    let restored = std::thread::scope(|scope| {
        let back = scope.spawn(|| to(with_merge));
        assert!(wait_fault(&ours).is_some());
        fx.store().arm(Seam::CommitSyncFails);
        release_fault(&ours);
        back.join().unwrap().unwrap()
    });

    assert!(restored.unrecorded.is_some());
    assert_eq!(files(&ours), merged);
}

/// Putting single files back is an edit, and no reason to bring them again.
#[test]
fn what_the_parent_undoes_stays_undone() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    let first = pair.merge(&s).unwrap();
    let before = first.repos[&fx.rn("tool")].before.unwrap();
    let gone = rps(&["src/gone.ts"]);
    restore(&fx, &pair.parent, "tool", before, Some(&gone)).unwrap();
    fs::write(theirs.join("src/second.ts"), "second\n").unwrap();

    let second = pair.merge(&s).unwrap();

    assert_eq!(changes(&second, "tool"), ["src/second.ts Added"]);
    assert_eq!(second.repos[&fx.rn("tool")].since, MergeSince::Merge);
    let now = files(&ours);
    assert_eq!(now["src/gone.ts"], "gone\n");
    assert_eq!(now["src/new.ts"], "new\n");
}

#[test]
fn a_workspace_with_nothing_to_bring_is_not_replaced() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["front", "tool"]);
    // Both made the same change in one repo, and the fork did nothing in the
    // other.
    let (ours, theirs) = pair.both(&fx, "tool");
    for ws in [&ours, &theirs] {
        fs::write(ws.join("src/new.ts"), "the same\n").unwrap();
    }
    let front = pair.both(&fx, "front").0;
    fs::write(front.join("notes.md"), "of the parent\n").unwrap();
    let before = seen(&fx, &pair.parent);

    let got = pair.merge(&s).unwrap();

    assert!(got.clean);
    assert_eq!(seen(&fx, &pair.parent), before);
    assert_eq!(got.snapshot, None, "nothing was replaced");
    let records = pair.records(&fx);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].state, MergeProgress::Done);
    assert!(records[0].repos.values().all(|r| r.generation.is_none()));
    let open = snap::open_snapshots(&fx);
    assert_eq!(open.len(), 1, "the one the fork was made of: {open:?}");
}

/// The fork never worked there, so there is nothing to merge.
#[test]
fn a_repo_the_parent_added_after_the_fork_stays_out() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let theirs = pair.both(&fx, "tool").1;
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    s.add(&pair.parent, &[fx.rn("front")]).unwrap();
    let front = pair.both(&fx, "front").0;
    fs::write(front.join("notes.md"), "of the parent\n").unwrap();
    let before = generation(&fx, &pair.parent, "front");

    let got = pair.merge(&s).unwrap();

    assert!(got.clean, "{got:?}");
    let repos: Vec<&str> = got.repos.keys().map(|r| r.as_str()).collect();
    assert_eq!(repos, ["tool"]);
    assert_eq!(changes(&got, "tool"), ["src/new.ts Added"]);
    assert_eq!(generation(&fx, &pair.parent, "front"), before);
    let notes = fs::read_to_string(front.join("notes.md")).unwrap();
    assert_eq!(notes, "of the parent\n");
}

/// The files stay where they are. Only what strata sees of them changes.
#[test]
fn a_merge_that_changes_ignore_rules_says_what_they_do() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    fs::write(ours.join("notes.md"), "of the parent\n").unwrap();
    fx.sb.write(&ours, "dist/app.js", b"built by the parent\n");
    let rules = ".DS_Store\nnode_modules/\n.cache/\n.env\n*.md\n";
    fs::write(theirs.join(".gitignore"), rules).unwrap();

    let got = pair.merge(&s).unwrap();

    let row = &got.repos[&fx.rn("tool")];
    assert_eq!(row.now_ignored, rps(&["notes.md"]));
    assert_eq!(row.now_visible, rps(&["dist/app.js"]));
    let now = files(&ours);
    assert_eq!(now["notes.md"], "of the parent\n");
    assert_eq!(now["dist/app.js"], "built by the parent\n");
}

/// A sync left a conflict to be looked at. A merge does not close it.
#[test]
fn an_open_conflict_of_the_parent_stays_open() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let ours = ws(&fx, &parent, "tool");
    fs::write(ours.join("src/index.ts"), "of the session\n").unwrap();
    let (base, head) = advance(&fx, &s, "tool", &[("src/index.ts", b"of main\n")]);
    let id = fx.gits[&fx.rn("tool")].repo_id();
    let moved = s.move_workspace(&parent, &id, base, head).unwrap();
    assert_eq!(moved.conflicts, rps(&["src/index.ts"]));

    let pair = Pair::of(&s, parent);
    let theirs = pair.both(&fx, "tool").1;
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    let got = pair.merge(&s).unwrap();

    assert_eq!(changes(&got, "tool"), ["src/new.ts Added"]);
    let record = fx.store().session(&pair.parent).unwrap().unwrap();
    let row = &record.workspaces[&fx.rn("tool")];
    assert_eq!(row.conflicts, rps(&["src/index.ts"]));
}

fn refused(e: StrataError) -> (Code, String) {
    let reason = reason(&e).unwrap_or_else(|| panic!("no reason: {e:?}"));
    (e.code, reason.to_owned())
}

#[test]
fn only_the_parent_takes_the_work_of_a_fork() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let other = session(&fx, &s, &["tool"]);
    let merge = |from: &SessionId, into: &SessionId| {
        let ask = MergeAsk {
            from: from.clone(),
            into: into.clone(),
            ..pair.ask()
        };
        refused(s.merge_fork(&ask, MergeTrackers::default()).unwrap_err())
    };
    let invalid = |reason: &str| (Code::InvalidInput, reason.to_owned());
    assert_eq!(merge(&pair.parent, &pair.fork), invalid("not_a_fork"));
    assert_eq!(merge(&other, &pair.parent), invalid("not_a_fork"));
    assert_eq!(merge(&pair.fork, &other), invalid("not_the_parent"));
    assert_eq!(merge(&pair.fork, &pair.fork), invalid("not_the_parent"));

    // The fork outlives its parent, and has nowhere to go then.
    support::fork::discard(&s, &pair.parent);
    let e = pair.merge(&s).unwrap_err();
    assert_eq!(e.code, Code::NoSuchSession, "{e:?}");
    assert_eq!(detail_str(&e, "session"), Some(pair.parent.as_str()));
    assert_eq!(s.status(&pair.fork).unwrap().state, SessionState::Active);
}

#[test]
fn a_parent_on_another_base_takes_no_merge() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let theirs = pair.both(&fx, "tool").1;
    fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
    let (base, head) = advance(&fx, &s, "tool", &[("src/up.ts", b"upstream\n")]);
    let id = fx.gits[&fx.rn("tool")].repo_id();
    s.move_workspace(&pair.parent, &id, base, head).unwrap();
    let before = (seen(&fx, &pair.parent), seen(&fx, &pair.fork));

    for asked in [pair.dry_run(&s), pair.merge(&s)] {
        let e = asked.unwrap_err();
        assert_eq!(e.code, Code::HeadMoved, "{e:?}");
        assert_eq!(reason(&e), Some("parent_moved"));
        let detail = e.detail.as_ref().unwrap();
        assert!(detail["repos"]["tool"]["parent"]["tree"].is_string());
    }
    assert_eq!((seen(&fx, &pair.parent), seen(&fx, &pair.fork)), before);
}
