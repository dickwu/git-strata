//! `git-strata compare` end to end (cli.md, "Comparing forks").

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use strata_types::SessionId;
use support::live::{Live, write};
use support::{FakeDaemon, Home};

/// A session `T-parent` with two forks, `try-a` and `try-b`, whose repo has
/// one check.
fn forked(live: &Live) -> [SessionId; 2] {
    live.new_session("T-parent", "tool");
    let made = live.run(&["snapshot", "create", "--session", "T-parent"]);
    let snap = made.ok()["snapshot"]["id"].as_str().unwrap().to_owned();
    ["try-a", "try-b"].map(|ticket| {
        let made = live.run(&["fork", "--snapshot", &snap, "--ticket", ticket]);
        serde_json::from_value(made.ok()["manifest"]["id"].clone()).unwrap()
    })
}

fn live(check: &str) -> Live {
    let live = Live::new(&["tool"], &[("a.txt", b"one\ntwo\n")]);
    let file = live.home.config_dir().join("config.toml");
    let config = std::fs::read_to_string(&file).unwrap();
    let repo = "default_branch = \"main\"\n";
    assert_eq!(config.matches(repo).count(), 1);
    let config = config.replace(repo, &format!("{repo}checks = [{check:?}]\n"));
    std::fs::write(&file, config).unwrap();
    live
}

#[test]
fn each_fork_has_a_line_and_a_failed_check_is_no_error() {
    let live = live("grep -q one a.txt");
    live.serve(|_| {
        let [a, b] = forked(&live);
        write(&live.ws(&a, "tool"), "new.txt", b"new\n");
        write(&live.ws(&b, "tool"), "a.txt", b"ONE\ntwo\nthree\n");
        let parent = live.run(&["status", "--session", "T-parent"]).ok();
        let parent = parent["manifest"]["id"].as_str().unwrap().to_owned();

        let run = live.run(&["compare", "--parent", "T-parent"]);
        let said = format!(
            "running the checks of the forks of {parent}, one fork after the other\n\
             {a} (try-a): 1 files, +1 -0; checks passed in tool\n\
             {b} (try-b): 1 files, +2 -1; checks failed in tool\n"
        );
        assert_eq!(run.stderr, said);
        assert_eq!(run.stdout.lines().count(), 1, "one envelope: {run:?}");
        assert_eq!(run.code, 0);
        let told = run.ok();
        let start = &told["groups"][0]["start"]["repos"]["tool"]["checks"];
        assert_eq!(start["passed"], true);

        // By id, and without the checks.
        let run = live.run(&["compare", "--parent", &parent, "--no-checks"]);
        let said = format!("{a} (try-a): 1 files, +1 -0\n{b} (try-b): 1 files, +2 -1\n");
        assert_eq!(run.stderr, said);
        run.ok();
    });
}

#[test]
fn what_is_not_comparable_is_a_warning() {
    let live = Live::with_deps(&["tool"], &[("a.txt", b"a\n")], &["tool"]);
    live.serve(|_| {
        let [a, _] = forked(&live);
        write(&live.ws(&a, "tool"), "bun.lock", b"lock v2\n");
        let run = live.run(&["compare", "--parent", "T-parent", "--no-checks"]);
        let warned =
            format!("warning: {a}: tool: installs from other files than the start: bun.lock\n");
        assert!(run.stderr.contains(&warned), "{run:?}");
        assert_eq!(run.ok()["groups"][0]["forks"][0]["comparable"], false);
    });
}

const COMPARE: [&str; 3] = ["compare", "--parent", "s-aaaaaaaa"];

/// Refused before anything is asked of a daemon: none is running here.
#[test]
fn the_parent_has_to_be_named() {
    let run = Home::new().run(&["compare"]);
    assert_eq!(run.err_code(), "InvalidInput", "{run:?}");
}

/// An older daemon has no such method and gets no such request.
#[test]
fn an_older_daemon_is_named_as_the_reason() {
    let home = Home::new();
    let daemon = FakeDaemon::start(&home.socket(), |q: &Value| {
        let status = json!({ "features": ["snapshot", "session.fork"] });
        json!({ "id": q["id"], "ok": true, "data": status })
    });
    let run = home.run(&COMPARE);
    let why = (run.err_code(), run.reason());
    assert_eq!(why, ("Unsupported".into(), "daemon_too_old".into()));
    assert_eq!(run.env()["error"]["detail"]["feature"], "session.compare");
    let asked = daemon.requests();
    assert!(asked.iter().all(|r| r["method"] == "daemon_status"));
}

/// Another comparison runs its checks: the CLI asks again, and says why.
#[test]
fn a_running_comparison_is_waited_for() {
    let home = Home::new();
    let tries = AtomicUsize::new(0);
    let daemon = FakeDaemon::start(&home.socket(), move |q: &Value| {
        if q["method"] == "daemon_status" {
            let status = json!({ "features": ["session.compare"] });
            return json!({ "id": q["id"], "ok": true, "data": status });
        }
        if tries.fetch_add(1, Ordering::SeqCst) == 0 {
            let detail = json!({ "reason": "compare_running", "retry_safe": true });
            let error = json!({ "code": "Busy", "message": "not now", "detail": detail });
            return json!({ "id": q["id"], "ok": false, "error": error });
        }
        let told = json!({ "parent": "s-aaaaaaaa", "groups": [], "not_compared": [], "next": "" });
        json!({ "id": q["id"], "ok": true, "data": told })
    });
    let run = home.run(&[&["--progress"], &COMPARE[..]].concat());
    let said = "waiting (0s): compare; another comparison is running its checks; retrying\n";
    assert!(run.stderr.ends_with(said), "{run:?}");
    run.ok();
    let sent = daemon.operations();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["params"], sent[1]["params"]);
}
