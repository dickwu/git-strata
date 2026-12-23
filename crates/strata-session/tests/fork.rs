//! Forks (session.md, "Forks"): every fork of one snapshot starts from the
//! same state, shares nothing with its siblings or its parent, and needs
//! neither of them, nor the snapshot, afterwards.

mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use strata_session::{Layout, ParentNow, SessionState, Sessions};
use strata_store::{ForkState, PublishPhase, SnapshotHold};
use strata_types::{
    BaseGen, Batch, Code, CommitOid, DepsDrift, EntryKind, ReleaseGroup, SessionId, StrataError,
    UncapturedKind,
};
use support::fork::{ask, discard, files, fork, start_of};
use support::snap::{self, session, take, ws};
use support::*;

/// A `tool` with a file to delete, one to rename and ignored places, in the
/// commit every session starts from.
fn project() -> Fx {
    let fx = Fx::new();
    let main = fx.main("tool");
    let rules = b".DS_Store\nnode_modules/\n.cache/\n.env\n*.log\ndist/\n";
    let old_name = b"a file with enough text in it to be told apart\n";
    let more: &[(&str, &[u8])] = &[
        (".gitignore", rules),
        ("src/gone.ts", b"gone\n"),
        ("src/old_name.ts", old_name),
        ("run.sh", b"#!/bin/sh\n"),
    ];
    fx.sb.commit(&main, more, "more");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    fx
}

/// One change of every kind in the parent's `tool`.
fn change_everything(fx: &Fx, tool: &Path) {
    fs::write(tool.join("src/index.ts"), "edited\n").unwrap();
    fs::remove_file(tool.join("src/gone.ts")).unwrap();
    fs::rename(tool.join("src/old_name.ts"), tool.join("src/new_name.ts")).unwrap();
    fs::set_permissions(tool.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("src/index.ts", tool.join("link")).unwrap();
    fx.sb.write(tool, "notes/untracked.md", b"untracked\n");
    fx.sb
        .write(tool, "dist/forced.js", b"ignored, but staged\n");
    fx.sb.git(tool, &["add", "-f", "dist/forced.js"]);
}

fn reason(e: &StrataError) -> &str {
    e.detail.as_ref().unwrap()["reason"].as_str().unwrap()
}

#[test]
fn a_fork_starts_where_the_snapshot_has_its_parent() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let tool = ws(&fx, &parent, "tool");
    change_everything(&fx, &tool);
    let want = files(&tool);
    let snapshot = take(&s, &snap::ask(&parent)).unwrap();
    // The parent goes on; a fork has to come from the snapshot.
    fs::write(tool.join("src/index.ts"), "later\n").unwrap();
    fs::write(tool.join("later.ts"), "later\n").unwrap();
    fs::remove_file(tool.join("link")).unwrap();
    let (parent_now, mains) = (files(&tool), [fx.main_snap("tool"), fx.main_snap("front")]);

    let got = fork(&s, &snapshot.request.id).unwrap();

    let id = &got.manifest.id;
    assert_eq!(files(&ws(&fx, id, "tool")), want);
    assert_eq!(files(&tool), parent_now, "the parent is not touched");
    let mains_now = [fx.main_snap("tool"), fx.main_snap("front")];
    for (before, after) in mains.iter().zip(&mains_now) {
        assert_eq!((&before.tree, &before.index), (&after.tree, &after.index));
    }

    // Its repos, each where the snapshot has it, kept by its own pins.
    let record = &got.fork;
    let names = (&record.session, &record.parent, &record.snapshot);
    assert_eq!(names, (id, &parent, &snapshot.request.id));
    assert_eq!(record.state, ForkState::Ready);
    for repo in ["front", "tool"] {
        let (from, to) = (snap::repo(&snapshot, repo), &record.repos[&fx.rn(repo)]);
        let ws = &got.manifest.repos[&fx.rn(repo)];
        assert_eq!(
            (&ws.head, &ws.base, ws.tracked),
            (&from.head, &from.base, from.tracked)
        );
        assert_eq!(
            (&to.head, &to.base, to.tracked),
            (&from.head, &from.base, from.tracked)
        );
        assert_eq!(to.ref_name, format!("refs/strata/pins/{id}"));
        assert!(
            fx.pins(repo)
                .contains(&format!("{} {}", to.ref_name, from.head))
        );
    }
    assert_eq!(
        record.repos[&fx.rn("front")].checkpoint,
        None,
        "a sibling has none"
    );

    // The start is recorded in the fork itself, entry for entry.
    let start = start_of(&fx, record, "tool");
    assert_eq!(
        start.entries,
        snap::checkpoint_of(&fx, &snapshot, "tool").entries
    );
    assert_eq!(
        start.reason.snapshot_id().as_ref(),
        Some(&snapshot.request.id)
    );
    let forced = start
        .entries
        .iter()
        .find(|e| e.path.as_str() == "dist/forced.js");
    assert!(matches!(forced.unwrap().kind, EntryKind::Added { .. }));

    // A normal session otherwise, with a git of its own.
    assert_eq!(s.status(id).unwrap().state, SessionState::Active);
    let there = ws(&fx, id, "tool");
    let status = fx.sb.git(&there, &["status", "--porcelain"]);
    assert!(status.contains("A  dist/forced.js"), "{status}");
    assert!(status.contains("?? notes/"), "{status}");
    assert_eq!(fx.store().snapshot_holds(&snapshot.request.id).unwrap(), []);
}

#[test]
fn nothing_git_ignores_in_the_parent_reaches_a_fork() {
    let fx = project();
    let main = fx.main("tool");
    fs::write(main.join(".env"), "SECRET=main\n").unwrap();
    fx.sb.write(&main, ".cache/built", b"cache of main\n");
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let tool = ws(&fx, &parent, "tool");
    assert_eq!(
        fs::read_to_string(tool.join(".env")).unwrap(),
        "SECRET=main\n"
    );
    fs::write(tool.join(".env"), "SECRET=parent\n").unwrap();
    fs::write(tool.join(".cache/built"), "cache of the parent\n").unwrap();
    fs::write(tool.join("server.log"), "runtime state\n").unwrap();
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    fs::write(main.join(".env"), "SECRET=main, rotated\n").unwrap();

    let got = fork(&s, &snapshot).unwrap();
    let there = files(&ws(&fx, &got.manifest.id, "tool"));
    assert_eq!(there[".env"], "SECRET=main, rotated\n");
    assert_eq!(there[".cache/built"], "cache of main\n");
    assert_eq!(there.get("server.log"), None);
    assert!(got.seeds_skipped.is_empty(), "{:?}", got.seeds_skipped);
    let row = fx.store().session(&got.manifest.id).unwrap().unwrap();
    let seeds = &row.workspaces[&fx.rn("tool")].seeds;
    assert_eq!(seeds.len(), 1, "{seeds:?}");
    assert_eq!(seeds[0].source, main.join(".env"));

    let plain = strata_session::ForkAsk {
        no_seed_caches: true,
        ..ask(&snapshot)
    };
    let plain = s.fork(&plain).unwrap();
    let there = files(&ws(&fx, &plain.manifest.id, "tool"));
    assert_eq!(there.get(".cache/built"), None);
    assert!(there.contains_key(".env"));
}

#[test]
fn a_seed_gives_way_to_what_the_parent_has_in_its_place() {
    let mut fx = project();
    let main = fx.main("tool");
    fx.sb
        .commit(&main, &[("gen/keep.txt", b"keep\n")], "a directory");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    fx.cfg_mut("tool").seed_caches = rps(&["gen/dist", ".cache"]);
    fs::write(main.join(".env"), "main\n").unwrap();
    fx.sb.write(&main, "gen/dist/built", b"main\n");
    fx.sb.write(&main, ".cache/built", b"main\n");
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let tool = ws(&fx, &parent, "tool");
    fs::write(tool.join(".env"), "part of the work now\n").unwrap();
    fx.sb.git(&tool, &["add", "-f", ".env"]);
    fs::remove_dir_all(tool.join("gen")).unwrap();
    fs::write(tool.join("gen"), "a file now\n").unwrap();
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;

    let got = fork(&s, &snapshot).unwrap();
    let there = files(&ws(&fx, &got.manifest.id, "tool"));
    assert_eq!(there[".env"], "part of the work now\n");
    assert_eq!(there["gen"], "a file now\n");
    assert_eq!(there[".cache/built"], "main\n");
    assert_eq!(
        got.seeds_skipped[&fx.rn("tool")],
        rps(&["gen/dist", ".env"])
    );
    let row = fx.store().session(&got.manifest.id).unwrap().unwrap();
    assert_eq!(row.workspaces[&fx.rn("tool")].seeds, []);
}

/// Candidates are made side by side, and none sees what another writes.
#[test]
fn sibling_forks_are_equal_and_isolated() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool", "front"]);
    let tool = ws(&fx, &parent, "tool");
    change_everything(&fx, &tool);
    fs::write(
        ws(&fx, &parent, "front").join("src/index.ts"),
        "front too\n",
    )
    .unwrap();
    let want = files(&tool);
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;

    let made: Vec<SessionId> = std::thread::scope(|scope| {
        let one = || fork(&s, &snapshot).unwrap().manifest.id;
        let all: Vec<_> = (0..3).map(|_| scope.spawn(one)).collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let trees: Vec<PathBuf> = made.iter().map(|id| ws(&fx, id, "tool")).collect();
    for (id, tree) in made.iter().zip(&trees) {
        assert_eq!(files(tree), want);
        let front = files(&ws(&fx, id, "front"));
        assert_eq!(front["src/index.ts"], "front too\n");
    }

    fs::write(trees[0].join("src/index.ts"), "the first candidate\n").unwrap();
    fs::write(trees[0].join("notes/untracked.md"), "appended\n").unwrap();
    fs::remove_file(trees[0].join("run.sh")).unwrap();
    fx.sb.git(&trees[1], &["add", "-A"]);
    for tree in [&tool, &trees[1], &trees[2]] {
        assert_eq!(files(tree), want, "{}", tree.display());
    }
    // Neither the shared base nor a later fork has any of it.
    let base = &fx
        .store()
        .session(&made[0])
        .unwrap()
        .unwrap()
        .manifest
        .repos[&fx.rn("tool")]
        .base;
    let base = fx.store().base_dir(base);
    assert_eq!(
        fs::read_to_string(base.join("src/index.ts")).unwrap(),
        "export {}\n"
    );
    let late = fork(&s, &snapshot).unwrap().manifest.id;
    assert_eq!(files(&ws(&fx, &late, "tool")), want);

    let family = fx.store().forks_of(&parent).unwrap();
    assert_eq!(family.len(), 4);
    assert!(family.iter().all(|f| f.snapshot == snapshot));
}

/// Everything a fork needs is its own: the snapshot and the parent can go,
/// and every collector can run.
#[test]
fn a_fork_outlives_its_snapshot_and_its_parent() {
    let mut fx = project();
    let main = fx.main("tool");
    let only = fx
        .sb
        .commit(&main, &[("only.txt", b"on no branch\n")], "unpushed");
    let (id, want) = {
        let s = fx.sessions();
        let parent = snap::session_at(&fx, &s, &["front", "tool"], &only);
        let tool = ws(&fx, &parent, "tool");
        change_everything(&fx, &tool);
        let want = files(&tool);
        let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
        let id = fork(&s, &snapshot).unwrap().manifest.id;
        fx.sb.git(&main, &["reset", "-q", "--hard", "HEAD~1"]);
        s.release_snapshot(&snapshot, strata_store::ReleaseReason::Dropped)
            .unwrap();
        discard(&s, &parent);
        (id, want)
    };

    fx.close_store();
    fx.reopen_store();
    let s = fx.sessions();
    s.recover().unwrap();
    snap::collect_everything(&fx);
    let record = fx.store().fork_of(&id).unwrap().unwrap();
    assert_eq!(record.state, ForkState::Ready);
    assert!(
        snap::has_object(&fx, "tool", &only),
        "its pin keeps the commit"
    );
    let start = start_of(&fx, &record, "tool");
    assert_eq!(
        snap::content(&fx, &start, "src/index.ts").unwrap(),
        b"edited\n"
    );
    assert_eq!(s.status(&id).unwrap().state, SessionState::Active);
    let tool = ws(&fx, &id, "tool");
    assert_eq!(files(&tool), want);
    assert_eq!(fx.sb.git(&tool, &["show", "HEAD:only.txt"]), "on no branch");

    // And it can be the start of the next round.
    let again = take(&s, &snap::ask(&id)).unwrap().request.id;
    let next = fork(&s, &again).unwrap();
    assert_eq!(next.fork.parent, id);
    assert_eq!(files(&ws(&fx, &next.manifest.id, "tool")), want);
}

#[test]
fn what_a_snapshot_left_out_is_named_and_not_in_the_fork() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    fs::write(
        ws(&fx, &parent, "front").join("src/index.ts"),
        "a sibling's edit\n",
    )
    .unwrap();
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    let got = fork(&s, &snapshot).unwrap();
    let left_out = &got.snapshot.repos[&fx.rn("front")].uncaptured;
    assert_eq!(left_out[0].kind, UncapturedKind::UntrackedChanges);
    let front = files(&ws(&fx, &got.manifest.id, "front"));
    assert_eq!(front["src/index.ts"], "export {}\n");
}

/// The rules outside the repo can change between the snapshot and a fork.
#[test]
fn a_file_that_a_new_exclude_rule_hides_is_still_part_of_the_state() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let tool = ws(&fx, &parent, "tool");
    fs::write(tool.join("plan.txt"), "untracked work\n").unwrap();
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    fx.sb
        .write(&fx.main("tool"), ".git/info/exclude", b"plan.txt\n");

    let got = fork(&s, &snapshot).unwrap();
    let there = ws(&fx, &got.manifest.id, "tool");
    assert_eq!(files(&there)["plan.txt"], "untracked work\n");
    let start = start_of(&fx, &got.fork, "tool");
    assert_eq!(
        snap::content(&fx, &start, "plan.txt").unwrap(),
        b"untracked work\n"
    );
    let status = fx.sb.git(&there, &["status", "--porcelain"]);
    assert_eq!(status, "A  plan.txt");
}

#[test]
fn only_a_snapshot_work_may_start_from_can_be_forked() {
    let mut fx = project();
    let (expired, dropped, ready) = {
        let s = fx.sessions();
        let parent = session(&fx, &s, &["tool"]);
        let brief = strata_session::SnapshotAsk {
            keep: Duration::from_millis(1),
            ..snap::ask(&parent)
        };
        let expired = take(&s, &brief).unwrap().request.id;
        let dropped = take(&s, &snap::ask(&parent)).unwrap().request.id;
        s.release_snapshot(&dropped, strata_store::ReleaseReason::Dropped)
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        (
            expired,
            dropped,
            take(&s, &snap::ask(&parent)).unwrap().request.id,
        )
    };
    let nobody = strata_types::SnapshotId::try_from("snap-22222222".to_owned()).unwrap();
    let (rows, dirs) = (fx.session_rows(), fx.session_dirs());
    let refused = |s: &Sessions<'_>, id| {
        let e = fork(s, id).unwrap_err();
        assert_eq!((fx.session_rows(), fx.session_dirs()), (rows, dirs.clone()));
        e
    };
    let s = fx.sessions();
    let e = refused(&s, &nobody);
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, "no_such_snapshot"),
        "{e:?}"
    );
    let e = refused(&s, &expired);
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, "snapshot_expired"),
        "{e:?}"
    );
    let e = refused(&s, &dropped);
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, "snapshot_state"),
        "{e:?}"
    );
    let bad = strata_session::ForkAsk {
        ticket: Some("a/b\n".into()),
        ..ask(&ready)
    };
    assert_eq!(s.fork(&bad).unwrap_err().code, Code::InvalidInput);
    drop(s);

    // A repo that has left the configuration.
    fx.config.repos.remove(&repo_name("front"));
    fx.gits.remove(&repo_name("front"));
    let s = fx.sessions();
    assert_eq!(fork(&s, &ready).unwrap_err().code, Code::NoSuchRepo);
}

/// The holds a snapshot has are only those of forks still being built.
#[test]
fn a_snapshot_is_held_for_as_long_as_a_fork_is_being_built() {
    let fx = project();
    let s = fx.sessions();
    let repos = [fx.rn("tool")];
    let parent = s.new_with(None, &repos, Layout::Only).unwrap().manifest.id;
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    let pause = strata_session::SessionSeam::PauseAt {
        phase: "new.fork_state".into(),
    };
    s.arm(pause);
    let id = std::thread::scope(|scope| {
        let making = scope.spawn(|| fork(&s, &snapshot).unwrap().manifest.id);
        s.wait_paused();
        let holds = fx.store().snapshot_holds(&snapshot).unwrap();
        let session = match holds.as_slice() {
            [SnapshotHold::Fork { session }] => session.clone(),
            other => panic!("{other:?}"),
        };
        let e = s
            .release_snapshot(&snapshot, strata_store::ReleaseReason::Dropped)
            .unwrap_err();
        assert_eq!(reason(&e), "snapshot_held", "{e:?}");
        s.release();
        assert_eq!(making.join().unwrap(), session);
        session
    });
    s.release_snapshot(&snapshot, strata_store::ReleaseReason::Dropped)
        .unwrap();
    assert_eq!(s.status(&id).unwrap().state, SessionState::Active);
}

/// The snapshot says how the dependencies compared when it was taken, and the
/// fork how they do in its own workspaces on this machine now.
#[test]
fn dependencies_are_compared_again_in_the_finished_fork() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let package = ws(&fx, &parent, "tool").join("package.json");
    fs::write(package, r#"{ "name": "tool", "version": "2.0.0" }"#).unwrap();
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    fx.sb.set_bun_version("9.9.9");

    let got = fork(&s, &snapshot).unwrap();
    let then = |repo: &str| got.snapshot.repos[&fx.rn(repo)].deps.drift();
    assert_eq!(
        (then("tool"), then("front")),
        (vec![DepsDrift::Inputs], vec![])
    );
    let now = |repo: &str| got.deps[&fx.rn(repo)].drift();
    assert_eq!(now("tool"), [DepsDrift::Inputs, DepsDrift::Toolchain]);
    assert_eq!(
        now("front"),
        [DepsDrift::Toolchain],
        "an untracked sibling too"
    );
}

/// Commit a change of `file` to main, and build the base of that commit.
fn newer_main(fx: &Fx, s: &Sessions<'_>, file: &str) -> (CommitOid, BaseGen) {
    let main = fx.main("tool");
    let head = fx.sb.commit(&main, &[(file, b"main's\n")], "next");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    let head = CommitOid::try_from(head).unwrap();
    let base = s.ensure_base(&fx.rn("tool"), &head).unwrap();
    (head, base)
}

/// The parent moved to a newer main and kept its version of a file. Until it
/// merges the two, main's change is missing in every fork of it as well.
#[test]
fn files_the_parent_has_yet_to_merge_are_named() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let tool = fx.rn("tool");
    let parent = session(&fx, &s, &["tool"]);
    let file = ws(&fx, &parent, "tool").join("src/index.ts");
    fs::write(file, "the parent's\n").unwrap();
    let follow = |file: &str| {
        let (head, base) = newer_main(&fx, &s, file);
        let repo = fx.gits.get(&tool).unwrap().repo_id();
        s.move_workspace(&parent, &repo, base, head).unwrap()
    };
    assert_eq!(follow("src/index.ts").conflicts, rps(&["src/index.ts"]));

    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    let got = fork(&s, &snapshot).unwrap();
    assert_eq!(got.conflicts[&tool], rps(&["src/index.ts"]));
    let seen = s.status(&got.manifest.id).unwrap();
    assert_eq!(
        seen.workspaces[&tool].conflicts,
        [],
        "the parent settles them"
    );

    follow("other.txt");
    let later = fork(&s, &snapshot).unwrap();
    assert!(
        later.conflicts.is_empty(),
        "the parent is on another base now"
    );
}

/// A fork can be made of any snapshot. Whether its parent can still take its
/// work is said at once, not when it is merged.
#[test]
fn a_fork_says_what_keeps_it_from_being_merged() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let tool = fx.rn("tool");
    let parent = session(&fx, &s, &["tool"]);
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    let now = || fork(&s, &snapshot).unwrap().parent;
    assert_eq!(now(), ParentNow::default());

    // Only a move to a newer main waits for a fork, as long as nothing else is
    // about to move the parent.
    let (head, base) = newer_main(&fx, &s, "up.txt");
    let store = fx.store();
    let record = store.session(&parent).unwrap().unwrap();
    let from = &record.manifest.repos[&tool].base;
    let at = std::time::SystemTime::now();
    let due = store.enroll_main(&parent, &tool, from, &head, &base.tree, None, at);
    assert!(due.unwrap());
    assert_eq!(now(), ParentNow::default());
    let checkpoint = store.snapshot(&snapshot).unwrap().unwrap().manifest;
    let checkpoint = checkpoint.unwrap().repos[&tool].checkpoint.unwrap();
    let batch = Batch {
        session: parent.clone(),
        repo: tool.clone(),
        checkpoint,
        paths: rps(&["src/index.ts"]),
    };
    let group = ReleaseGroup {
        id: 0,
        batches: vec![batch],
    };
    let publish = store.record_publish(&group, at).unwrap();
    let leaving = ParentNow {
        leaving: vec![tool.clone()],
        ..ParentNow::default()
    };
    assert_eq!(now(), leaving, "it publishes");
    let (running, done) = (PublishPhase::Running, PublishPhase::Done);
    let ended = store.set_publish_phase(publish, running, done, None, at);
    assert!(ended.unwrap());
    let cleared = store.clear_planned_publish(&parent, &tool, publish);
    assert!(cleared.unwrap());
    assert_eq!(now(), ParentNow::default(), "nothing came of it");

    let plan = strata_store::ReplayPlan {
        session: parent.clone(),
        planned_head: head.to_string(),
        planned_tree: base.tree.to_string(),
    };
    store.plan_replay(&tool, &[plan], at).unwrap();
    assert_eq!(now(), leaving);

    let repo = fx.gits[&tool].repo_id();
    s.move_workspace(&parent, &repo, base, head).unwrap();
    let moved = ParentNow {
        moved: vec![tool.clone()],
        ..ParentNow::default()
    };
    assert_eq!(now(), moved);

    discard(&s, &parent);
    let closed = now();
    assert!(closed.closed && closed.moved.is_empty(), "{closed:?}");
}

/// A sync reads its session first and moves it later. The forks it names are
/// those there are by then.
#[test]
fn a_parent_leaves_the_forks_behind_that_it_has_when_it_moves() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let tool = fx.rn("tool");
    let parent = session(&fx, &s, &["tool"]);
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    let make = || fork(&s, &snapshot).unwrap().manifest.id;
    let now = || fx.store().session(&parent).unwrap().unwrap();
    let removed = make();
    let before = now();
    let later = make();
    discard(&s, &removed);
    assert_eq!(s.forks_left(&before).unwrap(), [], "it stands where it did");

    let (head, base) = newer_main(&fx, &s, "up.txt");
    let repo = fx.gits[&tool].repo_id();
    s.move_workspace(&parent, &repo, base, head).unwrap();
    assert_eq!(s.forks_left(&before).unwrap(), [later]);
    let after = now();
    assert_eq!(s.forks_left(&after).unwrap(), [], "that was before");
}

/// A checkpoint never holds what the configuration excludes, so the start of
/// such a fork could not be proved.
#[test]
fn a_snapshot_with_a_path_that_is_excluded_by_now_is_refused_by_name() {
    let mut fx = Fx::with(&["tool"]);
    let (parent, snapshot) = {
        let s = fx.sessions();
        let parent = session(&fx, &s, &["tool"]);
        let tool = ws(&fx, &parent, "tool");
        fx.sb.write(&tool, "gen/out.txt", b"generated\n");
        fs::write(tool.join("notes.txt"), "mine\n").unwrap();
        let taken = take(&s, &snap::ask(&parent)).unwrap();
        (parent, taken.request.id)
    };
    fx.cfg_mut("tool").seed_caches.push(rp("gen"));
    let s = fx.sessions();
    let e = fork(&s, &snapshot).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, "snapshot_config")
    );
    let detail = e.detail.unwrap();
    assert_eq!(detail["paths"], serde_json::json!(["gen/out.txt"]));
    assert!(fx.store().forks_of(&parent).unwrap().is_empty());

    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    let got = fork(&s, &snapshot).unwrap();
    let there = files(&ws(&fx, &got.manifest.id, "tool"));
    assert_eq!(there["notes.txt"], "mine\n");
    assert_eq!(there.get("gen/out.txt"), None);
}

/// Comparing siblings and merging one back both rely on the base staying the
/// one they were made on.
#[test]
fn a_fork_takes_new_dependencies_and_no_new_base() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let made = fork(&s, &take(&s, &snap::ask(&parent)).unwrap().request.id).unwrap();
    let id = &made.manifest.id;
    let at = made.manifest.repos[&fx.rn("tool")].clone();

    let install = DEFAULT_INSTALL.replace("module.exports = 1", "module.exports = 2");
    fx.sb.set_install_script(&install);
    let main = fx.main("tool");
    let newer = fx.sb.commit(&main, &[("bun.lock", b"lock 2\n")], "deps");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    let newer = CommitOid::try_from(newer).unwrap();
    let next = s.ensure_base(&fx.rn("tool"), &newer).unwrap();
    let repo = fx.gits.get(&fx.rn("tool")).unwrap().repo_id();
    let rebase =
        |to: &BaseGen, head: &CommitOid| s.move_workspace(id, &repo, to.clone(), head.clone());

    let e = rebase(&next, &newer).unwrap_err();
    assert_eq!((e.code, reason(&e)), (Code::InvalidInput, "fork_candidate"));
    assert_eq!(e.detail.unwrap()["parent"], parent.as_str());
    assert!(
        fx.store().move_intents(id).unwrap().is_empty(),
        "refused before anything was written"
    );

    let switched = s.ensure_base_for(&fx.rn("tool"), &at.base.tree, &next.deps);
    let switched = switched.unwrap();
    rebase(&switched, &at.head).unwrap();
    let now = fx.store().session(id).unwrap().unwrap().manifest;
    let now = &now.repos[&fx.rn("tool")];
    assert_eq!((&now.base, &now.head), (&switched, &at.head));
    rebase(&next, &newer).unwrap_err();
}

#[test]
fn status_links_a_fork_and_its_parent() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let snapshot = take(&s, &snap::ask(&parent)).unwrap().request.id;
    assert!(s.status(&parent).unwrap().forks.is_empty());
    let one = fork(&s, &snapshot).unwrap().manifest.id;
    let two = fork(&s, &snapshot).unwrap().manifest.id;

    let of_parent = s.status(&parent).unwrap();
    assert_eq!(of_parent.forks, [one.clone(), two.clone()]);
    assert_eq!(of_parent.forked_from, None);
    let of_fork = s.status(&one).unwrap();
    let from = of_fork.forked_from.unwrap();
    assert_eq!((from.session, from.snapshot), (parent.clone(), snapshot));
    assert!(of_fork.forks.is_empty());

    s.remove(&one, false, None).unwrap();
    assert_eq!(s.status(&parent).unwrap().forks, [two]);
}
