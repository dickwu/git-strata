//! §5.7 step 13: cargo and make build again from every file that a move changed,
//! also when the session came to a base that was made long before its last build.

mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::slice;
use std::time::{Duration, SystemTime};

use strata_session::{MoveResolution, SessionSeam};
use strata_types::CommitOid;
use support::*;

fn push(fx: &Fx, files: &[(&str, &[u8])]) -> CommitOid {
    let main = fx.main("tool");
    let head = fx.sb.commit(&main, files, "upstream");
    fx.sb.git(&main, &["push", "-q", "origin", "HEAD:main"]);
    CommitOid::try_from(head).unwrap()
}

/// Ten lines, of which the session changes the first and main the last.
fn lines(first: &str, last: &str) -> Vec<u8> {
    format!("{first}\n{}{last}\n", "between\n".repeat(8)).into_bytes()
}

fn relink(fx: &Fx, target: &str) {
    let link = fx.main("tool").join("link");
    let _ = fs::remove_file(&link);
    symlink(target, &link).unwrap();
    fx.sb.git(&fx.main("tool"), &["add", "link"]);
}

fn modified(path: &Path) -> SystemTime {
    fs::symlink_metadata(path).unwrap().modified().unwrap()
}

fn pause() {
    std::thread::sleep(Duration::from_millis(20));
}

#[test]
fn what_main_changed_is_newer_than_an_earlier_build() {
    let fx = Fx::with(&["tool"]);
    relink(&fx, "one");
    let text = lines("first", "last");
    let old = ["changed", "deleted", "merged", "run", "same", "swapped"];
    push(&fx, &old.map(|name| (name, &text[..])));
    let (repo, s) = (fx.rn("tool"), fx.sessions());
    let made = s.new(None, slice::from_ref(&repo)).unwrap().manifest;
    let (id, ws) = (made.id, made.repos[&repo].path.clone());

    relink(&fx, "two");
    let run = fx.main("tool").join("run");
    fs::set_permissions(run, fs::Permissions::from_mode(0o755)).unwrap();
    let theirs = lines("first", "theirs");
    let new = ["added", "changed", "deleted", "merged", "swapped"];
    fx.sb.git(&fx.main("tool"), &["add", "run"]);
    let head = push(&fx, &new.map(|name| (name, &theirs[..])));
    let base = s.ensure_base(&repo, &head).unwrap();

    pause();
    fx.sb.write(&ws, "merged", &lines("ours", "last"));
    fx.sb.write(&ws, "own", b"own\n");
    fs::remove_file(ws.join("deleted")).unwrap();
    fs::remove_file(ws.join("swapped")).unwrap();
    symlink("same", ws.join("swapped")).unwrap();
    let built = SystemTime::now();
    pause();
    let report = s.move_workspace(&id, &fx.gits[&repo].repo_id(), base, head);
    assert_eq!(report.unwrap().conflicts, rps(&["deleted", "swapped"]));

    for name in ["added", "changed", "merged", "own", "run"] {
        assert!(modified(&ws.join(name)) > built, "{name}");
    }
    assert!(modified(&ws.join("same")) < built);
    assert_eq!(
        fs::read(ws.join("merged")).unwrap(),
        lines("ours", "theirs")
    );
    // What is not a file has no time that a build goes by.
    assert_eq!(fs::read_link(ws.join("link")).unwrap(), Path::new("two"));
    assert_eq!(
        fs::read_link(ws.join("swapped")).unwrap(),
        Path::new("same")
    );
    assert!(!ws.join("deleted").exists());
}

/// Main has not touched a file, but a build may still know it with something
/// else in it: the session took a change back, or it has not built since an
/// earlier move.
#[test]
fn no_file_gets_older_than_it_was() {
    let fx = Fx::with(&["tool"]);
    push(&fx, &[("brought", b"1\n"), ("undone", b"1\n")]);
    let (repo, s) = (fx.rn("tool"), fx.sessions());
    let made = s.new(None, slice::from_ref(&repo)).unwrap().manifest;
    let (id, ws) = (made.id, made.repos[&repo].path.clone());
    // Both bases are older than the build.
    let bases = ["brought", "other"].map(|name| {
        let head = push(&fx, &[(name, b"2\n")]);
        (s.ensure_base(&repo, &head).unwrap(), head)
    });
    pause();
    fx.sb.write(&ws, "undone", b"mine\n");
    let built = SystemTime::now();
    pause();
    fx.sb.write(&ws, "undone", b"1\n");
    for (base, head) in bases {
        let moved = s.move_workspace(&id, &fx.gits[&repo].repo_id(), base, head);
        assert_eq!(moved.unwrap().conflicts, []);
        for name in ["brought", "undone"] {
            assert!(modified(&ws.join(name)) > built, "{name}");
        }
    }
}

/// A build that ends while the workspace moves has seen the old files too, also if
/// it leaves nothing behind that the last look before the swap finds.
#[test]
fn a_build_during_the_move_is_not_newer_either() {
    for phase in ["move.carry", "move.swap"] {
        let fx = Fx::with(&["tool"]);
        push(&fx, &[("changed", b"1\n")]);
        let (repo, s) = (fx.rn("tool"), fx.sessions());
        let made = s.new(None, slice::from_ref(&repo)).unwrap().manifest;
        let (id, ws) = (made.id, made.repos[&repo].path.clone());
        let head = push(&fx, &[("changed", b"2\n")]);
        let base = s.ensure_base(&repo, &head).unwrap();
        s.arm(SessionSeam::PauseAt {
            phase: phase.into(),
        });
        let repo = fx.gits[&repo].repo_id();
        let built = std::thread::scope(|scope| {
            let moving = scope.spawn(|| s.move_workspace(&id, &repo, base, head).map(drop));
            s.wait_paused();
            let built = SystemTime::now();
            pause();
            s.release();
            moving.join().unwrap().unwrap();
            built
        });
        assert_eq!(fs::read(ws.join("changed")).unwrap(), b"2\n");
        assert!(modified(&ws.join("changed")) > built, "{phase}");
    }
}

/// After a crash right behind the swap a human may accept the new tree. Nothing
/// sets the times in there again, so they have to be right already.
#[test]
fn a_tree_that_is_accepted_after_a_crash_has_the_times_too() {
    let mut fx = Fx::with(&["tool"]);
    push(&fx, &[("changed", b"1\n")]);
    let repo = fx.rn("tool");
    let (id, ws, built) = {
        let s = fx.sessions();
        let made = s.new(None, slice::from_ref(&repo)).unwrap().manifest;
        let head = push(&fx, &[("changed", b"2\n")]);
        let base = s.ensure_base(&repo, &head).unwrap();
        pause();
        let built = SystemTime::now();
        pause();
        s.arm(SessionSeam::StopAt {
            phase: "move.pin".into(),
        });
        let crashed = s.move_workspace(&made.id, &fx.gits[&repo].repo_id(), base, head);
        crashed.unwrap_err();
        (made.id, made.repos[&repo].path.clone(), built)
    };
    fx.close_store();
    fx.reopen_store();
    let s = fx.sessions();
    s.recover().unwrap();
    s.resolve_failed_move(&id, &repo, MoveResolution::Accept)
        .unwrap();
    assert_eq!(fs::read(ws.join("changed")).unwrap(), b"2\n");
    assert!(modified(&ws.join("changed")) > built);
}
