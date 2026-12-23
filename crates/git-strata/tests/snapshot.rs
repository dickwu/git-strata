//! `git-strata snapshot create|show|list|drop` end to end (cli.md,
//! "Snapshots").

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use strata_types::serde_rfc3339;
use support::live::{Live, write};
use support::{FakeDaemon, Home, Run};

/// `tool` is tracked and `front` is its untracked sibling.
fn live() -> Live {
    Live::new(&["tool", "front"], &[("a.txt", b"a\n")])
}

/// The data of a success that had nothing to say to a human.
fn quiet(run: &Run) -> Value {
    assert_eq!(run.stdout.lines().count(), 1, "one envelope: {run:?}");
    assert!(run.stderr.is_empty(), "{run:?}");
    run.ok()
}

#[test]
fn a_snapshot_is_created_shown_listed_and_dropped() {
    let live = live();
    live.serve(|_| {
        let id = live.new_session("T-snap", "tool");
        let ws = live.ws(&id, "tool");
        write(&ws, "b.txt", b"new\n");
        let args = [
            "snapshot",
            "create",
            "--strict",
            "--keep-days",
            "2",
            "--note",
            "before review",
        ];
        let made = quiet(&live.run_in(&ws, &args));
        let snap = &made["snapshot"];
        assert_eq!(
            (&snap["session"], &snap["state"], &snap["complete"]),
            (&json!(id), &json!("ready"), &json!(true))
        );
        assert_eq!(
            (&snap["strict"], &snap["note"]),
            (&json!(true), &json!("before review"))
        );
        let at = |key: &str| serde_rfc3339::parse(snap[key].as_str().unwrap()).unwrap();
        assert_eq!(
            at("expires").duration_since(at("created")).unwrap(),
            Duration::from_secs(2 * 24 * 3600)
        );
        assert!(
            snap["repos"]["tool"]["checkpoint"].is_u64()
                && snap["repos"]["front"]["checkpoint"].is_null()
        );

        let snapshot = snap["id"].as_str().unwrap();
        assert_eq!(quiet(&live.run(&["snapshot", "show", snapshot])), made);
        for selector in ["T-snap", id.as_str()] {
            let found = quiet(&live.run(&["snapshot", "list", "--session", selector]));
            assert_eq!(found["snapshots"][0]["id"], snapshot, "{selector}");
        }

        // The session goes; its snapshot stays and is still found by its id.
        std::fs::remove_file(ws.join("b.txt")).unwrap();
        live.run(&["rm", "--session", "T-snap"]).ok();
        let found = quiet(&live.run(&["snapshot", "list", "--session", id.as_str()]));
        assert_eq!(
            (
                &found["snapshots"][0]["id"],
                &found["snapshots"][0]["state"]
            ),
            (&json!(snapshot), &json!("ready"))
        );

        let dropped = quiet(&live.run(&["snapshot", "drop", snapshot]));
        assert_eq!(
            (&dropped["state"], &dropped["already"]),
            (&json!("released"), &json!(false))
        );
        assert_eq!(
            quiet(&live.run(&["snapshot", "drop", snapshot]))["already"],
            true
        );
        assert_eq!(
            quiet(&live.run(&["snapshot", "list"]))["snapshots"],
            json!([])
        );
        assert_eq!(
            quiet(&live.run(&["snapshot", "list", "--all"]))["snapshots"][0]["reason"],
            "dropped"
        );
    });
}

#[test]
fn a_dirty_sibling_is_a_warning_and_a_strict_refusal() {
    let live = live();
    live.serve(|_| {
        let id = live.new_session("T-dirty", "tool");
        write(&live.ws(&id, "front"), "a.txt", b"local\n");
        let run = live.run(&["snapshot", "create", "--session", "T-dirty"]);
        let snap = run.ok()["snapshot"].clone();
        assert_eq!((&snap["state"], &snap["complete"]), (&json!("ready"), &json!(false)));
        let said = "warning: front: the snapshot leaves out local changes of this untracked repo (1): a.txt\n";
        assert_eq!(run.stderr, said);
        assert_eq!(live.run(&["snapshot", "show", snap["id"].as_str().unwrap()]).stderr, said);

        let run = live.run(&["snapshot", "create", "--session", "T-dirty", "--strict"]);
        assert_eq!((run.code, run.err_code().as_str(), run.reason().as_str()), (1, "Dirty", "snapshot_incomplete"));
        let left_out = &run.env()["error"]["detail"]["uncaptured"]["front"][0];
        assert_eq!(left_out, &json!({ "kind": "untracked_changes", "paths": ["a.txt"], "count": 1 }));
        assert_eq!(live.run(&["snapshot", "list", "--all"]).ok()["snapshots"].as_array().unwrap().len(), 1);
    });
}

/// Refused before anything is asked of a daemon: none is running here.
#[test]
fn bad_arguments_are_refused_without_a_daemon() {
    let home = Home::new();
    for days in ["0", "91", "x"] {
        let run = home.run(&[
            "snapshot",
            "create",
            "--session",
            "s-aaaaaaaa",
            "--keep-days",
            days,
        ]);
        assert_eq!(run.err_code(), "InvalidInput", "{days}");
    }
    let run = home.run(&[
        "snapshot",
        "create",
        "--session",
        "s-aaaaaaaa",
        "--note",
        "",
    ]);
    assert_eq!(
        (run.err_code().as_str(), run.reason().as_str()),
        ("InvalidInput", "note")
    );
    for command in ["show", "drop"] {
        let run = home.run(&["snapshot", command, "s-aaaaaaaa"]);
        assert_eq!(
            (run.err_code().as_str(), run.reason().as_str()),
            ("InvalidInput", "snapshot_id"),
            "{command}"
        );
    }
}

/// An older daemon has no such method and gets no such request.
#[test]
fn an_older_daemon_is_named_as_the_reason() {
    let home = Home::new();
    let daemon = FakeDaemon::start(
        &home.socket(),
        |q| json!({ "id": q["id"], "ok": true, "data": { "features": ["store.archive"] } }),
    );
    let commands: [&[&str]; 4] = [
        &["snapshot", "create", "--session", "s-aaaaaaaa"],
        &["snapshot", "show", "snap-aaaaaaaa"],
        &["snapshot", "list"],
        &["snapshot", "drop", "snap-aaaaaaaa"],
    ];
    for args in commands {
        let run = home.run(args);
        assert_eq!(
            (run.err_code().as_str(), run.reason().as_str()),
            ("Unsupported", "daemon_too_old"),
            "{args:?}"
        );
        assert_eq!(run.env()["error"]["detail"]["feature"], "snapshot");
    }
    assert!(
        daemon
            .requests()
            .iter()
            .all(|r| r["method"] == "daemon_status")
    );
}

fn answer(q: &Value, data: Value) -> Value {
    json!({ "id": q["id"], "ok": true, "data": data })
}

fn busy(q: &Value, detail: Value) -> Value {
    let error = json!({ "code": "Busy", "message": "not now", "detail": detail });
    json!({ "id": q["id"], "ok": false, "error": error })
}

/// A daemon that is still starting refuses even the question whether it takes
/// snapshots, so `--wait` has to cover that question too.
#[test]
fn a_starting_daemon_is_waited_for_when_asked_to() {
    let home = Home::new();
    let asked = AtomicUsize::new(0);
    let daemon = FakeDaemon::start(&home.socket(), move |q| {
        if asked.fetch_add(1, Ordering::SeqCst) < 2 {
            return busy(q, json!({ "reason": "starting" }));
        }
        answer(q, json!({ "features": ["snapshot"], "snapshots": [] }))
    });
    let run = home.run(&["snapshot", "list"]);
    assert_eq!(
        (run.err_code().as_str(), run.reason().as_str()),
        ("Busy", "starting")
    );
    let run = home.run(&["snapshot", "list", "--wait"]);
    assert_eq!(run.ok()["snapshots"], json!([]), "{run:?}");
    let requests = daemon.requests();
    let methods: Vec<&Value> = requests.iter().map(|q| &q["method"]).collect();
    let probe = "daemon_status";
    assert_eq!(methods, [probe, probe, probe, "snapshot_list"]);
}

/// A restarting daemon refuses the drop, and then its reply is lost. Every
/// send is the same request, so a daemon that did it answers as before.
#[test]
fn a_drop_is_sent_again_as_the_same_request() {
    let home = Home::new();
    let sent = AtomicUsize::new(0);
    let daemon = FakeDaemon::start(&home.socket(), move |q| {
        if q["method"] == "daemon_status" {
            return answer(
                q,
                json!({ "features": ["snapshot", "envelope.request_id"] }),
            );
        }
        match sent.fetch_add(1, Ordering::SeqCst) {
            0 => busy(q, json!({ "reason": "upgrading", "retry_safe": true })),
            1 => Value::Null, // closes the connection
            _ => answer(q, json!({ "state": "released" })),
        }
    });
    let run = home.run(&["snapshot", "drop", "snap-aaaaaaaa"]);
    assert_eq!(run.ok()["state"], "released", "{run:?}");
    let mut drops = daemon.operations();
    for q in &mut drops {
        q["id"] = Value::Null; // of the frame, not of the request
    }
    assert!(drops[0]["request_id"].is_string(), "{drops:?}");
    assert_eq!(drops, vec![drops[0].clone(); 3]);
}

/// What a drop could not do, or let go of for good, is said to the human too.
#[test]
fn a_drop_says_what_is_left_and_what_is_lost() {
    let home = Home::new();
    let _daemon = FakeDaemon::start(&home.socket(), |q| {
        let error = json!({ "code": "Busy", "message": "the ref is locked", "detail": null });
        let data = json!({
            "features": ["snapshot"],
            "snapshot": "snap-aaaaaaaa",
            "state": "releasing",
            "pending": [{ "repo": "tool", "error": error }],
            "moved": [{ "repo": "front", "oid": "abc" }],
            "base_rev_unreferenced": [{ "kind": "base_rev_unreferenced", "repo": "api", "oid": "def" }],
        });
        json!({ "id": q["id"], "ok": true, "data": data })
    });
    let run = home.run(&["snapshot", "drop", "snap-aaaaaaaa"]);
    assert_eq!(run.ok()["state"], "releasing");
    let said: Vec<&str> = run.stderr.lines().collect();
    assert_eq!(
        said,
        [
            "warning: snap-aaaaaaaa is not released yet: tool: the ref is locked; the daemon tries again within the hour",
            "note: front: the ref of snap-aaaaaaaa was moved to abc by something else and stays",
            "warning: api: no ref contains def any more; to keep it: git branch NAME def",
        ]
    );
}
