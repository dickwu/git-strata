//! `git-strata fork` end to end (cli.md, "Forks").

mod support;

use serde_json::{Value, json};
use strata_types::SessionId;
use support::live::{Live, write};
use support::{FakeDaemon, Home};

/// `tool` is tracked and `front` is its untracked sibling.
fn live() -> Live {
    Live::new(&["tool", "front"], &[("a.txt", b"a\n")])
}

fn snapshot(live: &Live, session: &str) -> String {
    let made = live.run(&["snapshot", "create", "--session", session]).ok();
    made["snapshot"]["id"].as_str().unwrap().to_owned()
}

fn id_of(data: &Value) -> SessionId {
    serde_json::from_value(data["manifest"]["id"].clone()).unwrap()
}

#[test]
fn two_forks_of_a_snapshot_start_equal_and_go_their_own_way() {
    let live = live();
    live.serve(|_| {
        let parent = live.new_session("T-parent", "tool");
        write(&live.ws(&parent, "tool"), "b.txt", b"not published\n");
        let snap = snapshot(&live, "T-parent");
        let fork = |ticket: &str| {
            let run = live.run(&["fork", "--snapshot", &snap, "--ticket", ticket]);
            assert_eq!(run.stdout.lines().count(), 1, "one envelope: {run:?}");
            assert!(run.stderr.is_empty(), "{run:?}");
            run.ok()
        };
        let (a, b) = (fork("try-a"), fork("try-b"));
        assert_eq!(
            (&a["manifest"]["ticket"], &a["fork"]["parent"]),
            (&json!("try-a"), &json!(parent))
        );
        assert_eq!(a["fork"]["snapshot"], snap);

        let (a, b) = (live.ws(&id_of(&a), "tool"), live.ws(&id_of(&b), "tool"));
        write(&a, "b.txt", b"a's way\n");
        let read = |ws: &std::path::Path| std::fs::read_to_string(ws.join("b.txt")).unwrap();
        assert_eq!(read(&a), "a's way\n");
        assert_eq!(read(&b), "not published\n");
        assert_eq!(read(&live.ws(&parent, "tool")), "not published\n");

        // From inside a fork, as an agent would.
        let seen = live.run_in(&a, &["status"]).ok();
        assert_eq!(seen["forked_from"]["session"], json!(parent));
    });
}

#[test]
fn publish_and_sync_say_why_a_fork_does_neither() {
    let live = live();
    live.serve(|_| {
        live.new_session("T-parent", "tool");
        let snap = snapshot(&live, "T-parent");
        let made = live.run(&["fork", "--snapshot", &snap, "--ticket", "try"]);
        let ws = live.ws(&id_of(&made.ok()), "tool");
        write(&ws, "mine.txt", b"mine\n");
        let from = "try:tool:mine.txt";
        let refused: [&[&str]; 4] = [
            &["publish", "--from", from],
            &["publish", "--from", from, "--dry-run"],
            &["sync", "--session", "try"],
            &["add", "--session", "try", "--repo", "front"],
        ];
        for args in refused {
            let run = live.run(args);
            assert_eq!(
                (run.code, run.err_code().as_str(), run.reason().as_str()),
                (1, "InvalidInput", "fork_candidate"),
                "{args:?}: {run:?}"
            );
        }
        let checked = live.run(&["sync", "--check", "--session", "try"]).ok();
        assert_eq!(checked["upstream"]["repos"]["tool"]["following"], false);
    });
}

/// Content that did not reach the fork is said on stderr too.
#[test]
fn what_the_fork_does_not_have_is_a_warning() {
    let live = live();
    live.serve(|_| {
        let parent = live.new_session("T-parent", "tool");
        write(&live.ws(&parent, "front"), "a.txt", b"local\n");
        let snap = snapshot(&live, "T-parent");
        let run = live.run(&["fork", "--snapshot", &snap, "--ticket", "try"]);
        let said = "warning: front: the snapshot leaves out local changes of this untracked repo (1): a.txt\n";
        assert_eq!(run.stderr, said);
        assert_eq!(run.ok()["warnings"][0]["kind"], "uncaptured");
    });
}

/// Refused before anything is asked of a daemon: none is running here.
#[test]
fn bad_arguments_are_refused_without_a_daemon() {
    let home = Home::new();
    let missing: [&[&str]; 2] = [
        &["fork", "--ticket", "try"],
        &["fork", "--snapshot", "snap-aaaaaaaa"],
    ];
    for args in missing {
        assert_eq!(home.run(args).err_code(), "InvalidInput", "{args:?}");
    }
    let run = home.run(&["fork", "--snapshot", "s-aaaaaaaa", "--ticket", "try"]);
    assert_eq!(
        (run.err_code().as_str(), run.reason().as_str()),
        ("InvalidInput", "snapshot_id")
    );
}

const FORK: [&str; 5] = ["fork", "--snapshot", "snap-aaaaaaaa", "--ticket", "try"];

/// An older daemon has no such method and gets no such request.
#[test]
fn an_older_daemon_is_named_as_the_reason() {
    let home = Home::new();
    let daemon = FakeDaemon::start(
        &home.socket(),
        |q| json!({ "id": q["id"], "ok": true, "data": { "features": ["snapshot"] } }),
    );
    let run = home.run(&FORK);
    assert_eq!(
        (run.err_code().as_str(), run.reason().as_str()),
        ("Unsupported", "daemon_too_old")
    );
    assert_eq!(run.env()["error"]["detail"]["feature"], "session.fork");
    let asked = daemon.requests();
    assert!(asked.iter().all(|r| r["method"] == "daemon_status"));
}

/// While other forks are being made the CLI asks again, with the same request.
#[test]
fn a_full_queue_is_waited_for() {
    let home = Home::new();
    let tries = std::sync::atomic::AtomicUsize::new(0);
    let daemon = FakeDaemon::start(&home.socket(), move |q| {
        if q["method"] == "daemon_status" {
            let status = json!({ "features": ["snapshot", "session.fork"] });
            return json!({ "id": q["id"], "ok": true, "data": status });
        }
        if tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let detail = json!({ "reason": "fork_queue", "limit": 4, "retry_safe": true });
            let error = json!({ "code": "Busy", "message": "not now", "detail": detail });
            return json!({ "id": q["id"], "ok": false, "error": error });
        }
        let made = json!({ "manifest": { "id": "s-bbbbbbbb" }, "fork": {}, "warnings": [] });
        json!({ "id": q["id"], "ok": true, "data": made })
    });
    let run = home.run(&[&["--progress"], &FORK[..]].concat());
    assert_eq!(run.ok()["manifest"]["id"], "s-bbbbbbbb");
    let said = "waiting (0s): fork; 4 other forks are being created; retrying\n";
    assert_eq!(run.stderr, said);
    let sent = daemon.operations();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["params"], sent[1]["params"]);
}
