//! `git-strata merge` end to end (cli.md, "Merging a fork").

mod support;

use std::fs;

use serde_json::{Value, json};
use strata_types::SessionId;
use support::live::{Live, write};
use support::{FakeDaemon, Home};

fn live() -> Live {
    Live::new(&["tool"], &[("a.txt", b"one\ntwo\nthree\n")])
}

/// A session `T-parent` with an unpublished file, and a fork `try` of it.
fn pair(live: &Live) -> (SessionId, SessionId) {
    let parent = live.new_session("T-parent", "tool");
    write(&live.ws(&parent, "tool"), "b.txt", b"not published\n");
    let made = live.run(&["snapshot", "create", "--session", "T-parent"]);
    let snap = made.ok()["snapshot"]["id"].as_str().unwrap().to_owned();
    let made = live.run(&["fork", "--snapshot", &snap, "--ticket", "try"]);
    let fork = made.ok()["manifest"]["id"].clone();
    (parent, serde_json::from_value(fork).unwrap())
}

const MERGE: [&str; 5] = ["merge", "--from", "try", "--into", "T-parent"];

#[test]
fn a_fork_is_rehearsed_merged_and_kept() {
    let live = live();
    live.serve(|_| {
        let (parent, fork) = pair(&live);
        let (ours, theirs) = (live.ws(&parent, "tool"), live.ws(&fork, "tool"));
        write(&theirs, "a.txt", b"ONE\ntwo\nthree\n");
        write(&theirs, "new.txt", b"new\n");
        write(&ours, "a.txt", b"one\ntwo\nTHREE\n");

        let run = live.run(&[&MERGE[..], &["--dry-run"]].concat());
        assert_eq!(run.stderr, "tool: 2 files would change\n");
        let plan = run.ok();
        assert_eq!(
            (&plan["clean"], &plan["dry_run"]),
            (&json!(true), &json!(true))
        );
        assert!(!ours.join("new.txt").exists());

        let run = live.run(&MERGE);
        assert_eq!(run.stdout.lines().count(), 1, "one envelope: {run:?}");
        assert_eq!(run.stderr, "tool: 2 files changed\n");
        let done = run.ok();
        assert_eq!(
            (&done["from"], &done["into"]),
            (&json!(fork), &json!(parent))
        );
        let read = |path: &str| fs::read_to_string(ours.join(path)).unwrap();
        assert_eq!(read("a.txt"), "ONE\ntwo\nTHREE\n");
        assert_eq!(
            (read("b.txt"), read("new.txt")),
            ("not published\n".into(), "new\n".into())
        );
        let seen = live.run(&["status", "--session", "try"]).ok();
        assert_eq!(seen["state"], "Active");
    });
}

/// The answer of a merge that needs a decision is the report, whether that is
/// an error or not, and stderr names each path.
#[test]
fn a_conflict_names_its_paths_and_writes_nothing() {
    let live = live();
    live.serve(|_| {
        let (parent, fork) = pair(&live);
        write(&live.ws(&fork, "tool"), "b.txt", b"theirs\n");
        write(&live.ws(&parent, "tool"), "b.txt", b"ours\n");
        let said = "tool: conflict in b.txt (text)\n";

        let run = live.run(&[&MERGE[..], &["--dry-run"]].concat());
        assert_eq!(run.stderr, said);
        assert_eq!((run.code, &run.ok()["clean"]), (0, &json!(false)));
        let run = live.run(&MERGE);
        let why = (run.code, run.err_code(), run.reason());
        assert_eq!(
            why,
            (1, "Conflict".into(), "merge_conflicts".into()),
            "{run:?}"
        );
        assert_eq!(run.stderr, said);
        let env = run.env();
        let hunk = &env["error"]["detail"]["repos"]["tool"]["conflicts"][0]["hunks"][0];
        assert_eq!(
            (&hunk["ours"], &hunk["theirs"]),
            (&json!("ours\n"), &json!("theirs\n"))
        );
        let kept = fs::read_to_string(live.ws(&parent, "tool").join("b.txt")).unwrap();
        assert_eq!(kept, "ours\n");
    });
}

#[test]
fn a_shell_in_the_parent_is_told_where_to_run_it() {
    let live = live();
    live.serve(|_| {
        let (parent, fork) = pair(&live);
        write(&live.ws(&fork, "tool"), "new.txt", b"new\n");
        let inside = live.ws(&parent, "tool");
        let run = live.run_in(&inside, &MERGE);
        let why = (run.err_code(), run.reason());
        assert_eq!(why, ("OpenFiles".into(), "caller_cwd".into()), "{run:?}");
        let fix = format!("cd ~ && git-strata merge --from {fork} --into {parent}");
        assert_eq!(run.env()["error"]["detail"]["fix"], fix);

        live.run_in(&inside, &[&MERGE[..], &["--dry-run"]].concat())
            .ok();
        assert!(!inside.join("new.txt").exists());
        live.run_in(&inside, &[&MERGE[..], &["--allow-cwd"]].concat())
            .ok();
        assert!(inside.join("new.txt").exists());
    });
}

/// Refused before anything is asked of a daemon: none is running here.
#[test]
fn both_sessions_have_to_be_named() {
    let home = Home::new();
    let missing: [&[&str]; 3] = [
        &["merge"],
        &["merge", "--from", "try"],
        &["merge", "--into", "T-parent"],
    ];
    for args in missing {
        assert_eq!(home.run(args).err_code(), "InvalidInput", "{args:?}");
    }
}

/// An older daemon has no such method and gets no such request.
#[test]
fn an_older_daemon_is_named_as_the_reason() {
    let home = Home::new();
    let daemon = FakeDaemon::start(&home.socket(), |q: &Value| {
        let status = json!({ "features": ["snapshot", "session.fork"] });
        json!({ "id": q["id"], "ok": true, "data": status })
    });
    let run = home.run(&MERGE);
    let why = (run.err_code(), run.reason());
    assert_eq!(why, ("Unsupported".into(), "daemon_too_old".into()));
    assert_eq!(run.env()["error"]["detail"]["feature"], "session.merge");
    let asked = daemon.requests();
    assert!(asked.iter().all(|r| r["method"] == "daemon_status"));
}
