//! `daemon_status.runs` over real requests and a background pass (daemon.md
//! "Runs"). What the log keeps, and for how long, is tested in `src/runs.rs`.
#[path = "support/plans.rs"]
mod plans;
mod support;

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{Server, Trackers, catch_up_pass};
use strata_daemon::startup::Daemon;
use support::close::{advance, call, new, new_only, ok, publish};
use support::*;

/// The runs of `method`, newest first.
fn runs(server: &Server<'_, '_>, method: &str) -> Vec<Value> {
    let params = json!({ "verify": false, "runs": true });
    let status = ok(call(server, "daemon_status", params));
    let runs = status["runs"].as_array().unwrap().iter();
    runs.filter(|r| r["method"] == method).cloned().collect()
}

fn list<'v>(run: &'v Value, of: &str) -> &'v [Value] {
    run[of].as_array().unwrap()
}

/// The entry of the run's check.
fn check(run: &Value) -> Option<&Value> {
    list(run, "entries").iter().find(|e| e["name"] == "check")
}

fn with_check(repos: &[&str], check: &str) -> Dfx {
    let mut fx = Dfx::with(repos);
    for repo in fx.config.repos.values_mut() {
        repo.checks = vec![check.to_owned()];
    }
    fx.write_config();
    fx
}

/// Opens `gate` however the test ends: a check that waits for it must not
/// hold up the thread that the test joins.
struct Gate<'p>(&'p Path);

impl Drop for Gate<'_> {
    fn drop(&mut self) {
        let _ = fs::write(self.0, b"");
    }
}

#[test]
fn a_publish_can_be_watched_from_its_check_to_its_end() {
    let mut fx = Dfx::new();
    let (gate, wait) = (fx.sb.path("gate"), fx.sb.path("wait.sh"));
    let body = format!("while [ ! -e '{}' ]; do sleep 0.02; done\n", gate.display());
    fs::write(&wait, body).unwrap();
    let command = format!("sh {}", wait.display());
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().checks = vec![command.clone()];
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new_only(&server, &["tool"]);
    fs::write(ws(&core, &s, "tool").join("new.txt"), b"new\n").unwrap();

    let (seen, reply) = thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _open = Gate(&gate);
            let until = Instant::now() + Duration::from_secs(20);
            while Instant::now() < until {
                let run = runs(&server, "publish").into_iter().next();
                if run.as_ref().is_some_and(|run| check(run).is_some()) {
                    return run;
                }
                thread::sleep(Duration::from_millis(20));
            }
            None
        });
        let reply = publish(&server, &core, &s, "tool", &["new.txt"]);
        (watching.join().unwrap(), reply)
    });
    ok(reply);
    let seen = seen.expect("its check, while it runs");
    assert_eq!(seen["state"], "running", "{seen:#}");
    assert_eq!(check(&seen).unwrap()["took_ms"], Value::Null, "{seen:#}");
    let going: Vec<&Value> = list(&seen, "sections")
        .iter()
        .filter(|s| s["ended"] == false)
        .collect();
    assert_eq!(going.len(), 1, "{seen:#}");
    assert_eq!(
        (&going[0]["kind"], &going[0]["step"]),
        (&json!("publish"), &Value::Null),
        "{seen:#}"
    );

    let run = &runs(&server, "publish")[0];
    assert_eq!(run["id"], seen["id"], "the same one");
    assert_eq!(
        (&run["state"], &run["error"]),
        (&json!("done"), &Value::Null)
    );
    assert_eq!((&run["session"], &run["repo"]), (&json!(s), &json!("tool")));
    let check = check(run).unwrap();
    assert_eq!(check["about"], command.as_str(), "{run:#}");
    assert!(check["took_ms"].is_u64(), "{run:#}");
    assert_eq!(check["section"], going[0]["id"], "{run:#}");
    let moved = list(run, "sections").iter().find(|s| s["kind"] == "move");
    let moved = moved.unwrap_or_else(|| panic!("the session follows: {run:#}"));
    assert_eq!(moved["cause"], "publish");
    let steps = list(run, "entries").iter().filter(|e| e["kind"] == "step");
    let of_move = steps.filter(|e| e["section"] == moved["id"]).count();
    assert!(of_move > 1, "{run:#}");
    assert!(list(run, "sections").iter().all(|s| s["ended"] == true));

    // Only a client that asks gets them.
    let plain = ok(call(&server, "daemon_status", json!({ "verify": false })));
    assert!(plain.get("runs").is_none(), "{plain}");
}

#[test]
fn a_publish_that_its_check_stops_has_failed() {
    let fx = with_check(&["tool"], "false");
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new_only(&server, &["tool"]);
    fs::write(ws(&core, &s, "tool").join("new.txt"), b"new\n").unwrap();
    let reply = publish(&server, &core, &s, "tool", &["new.txt"]);
    let error = &reply["error"];
    assert_eq!(error["code"], "CheckFailed", "{reply:#}");

    let run = &runs(&server, "publish")[0];
    assert_eq!(run["state"], "failed", "{run:#}");
    let told = ["code", "message"].map(|k| (&run["error"][k], &error[k]));
    assert!(told.iter().all(|(run, reply)| run == reply), "{run:#}");
    assert_eq!(check(run).unwrap()["about"], "false", "{run:#}");
}

/// The plan of a later repo is checked before the first one is published, and
/// that is not a publish.
#[test]
fn a_strict_plan_has_sections_for_each_repo() {
    let fx = Dfx::with(&["tool", "web"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new_only(&server, &["tool", "web"]);
    for repo in ["tool", "web"] {
        fs::write(ws(&core, &s, repo).join(plans::FILE), b"planned\n").unwrap();
    }
    let plan = plans::prepare(&server, &core, &s, &["tool", "web"]);
    ok(plans::execute(&server, &plan));

    let sections = |method: &str| {
        let run = runs(&server, method).remove(0);
        let sections = list(&run, "sections").iter();
        let publish = sections.filter(|s| s["kind"] == "publish");
        let told = |s: &Value| {
            let words = ["repo", "step"].map(|k| s[k].as_str().unwrap_or("-").to_owned());
            assert_eq!(s["session"], run["sections"][0]["session"], "{run:#}");
            words.join(" ")
        };
        publish.map(told).collect::<Vec<_>>()
    };
    assert_eq!(sections("publish_prepare"), ["tool verify", "web verify"]);
    let expected = ["tool verify", "web verify", "tool -", "web -"];
    assert_eq!(sections("publish_execute"), expected);
}

#[test]
fn a_background_pass_is_a_run_with_what_it_moved() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new(&server);
    let later = SystemTime::now() + Duration::from_secs(3600);
    catch_up_pass(&d, later);
    assert!(runs(&server, "catch_up").is_empty(), "nothing to move");
    advance(&fx, &core, "tool", "next");
    let pass = catch_up_pass(&d, later);

    let runs = runs(&server, "catch_up");
    assert_eq!(runs.len(), 1, "{pass:?}");
    let run = &runs[0];
    assert_eq!(run["origin"], "background", "{run:#}");
    assert_eq!(run["state"], "done", "{run:#}");
    assert_eq!(run["session"], Value::Null, "a pass is not a session's");
    let moved = list(run, "sections").iter().find(|s| s["kind"] == "move");
    assert_eq!(moved.unwrap()["session"], json!(s), "{run:#}");
}

/// A checkpoint is taken after every command of an agent.
#[test]
fn a_request_without_long_work_has_no_run() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new_only(&server, &["tool"]);
    let reason = strata_types::CheckpointReason::Manual {
        message: "kept".into(),
    };
    let taken = json!({ "session": s, "repo": "tool", "reason": reason, "paths": [] });
    ok(call(&server, "checkpoint", taken));
    let missing = json!({ "session": "s-zzzzzzzz" });
    assert_eq!(call(&server, "sync", missing)["ok"], false);

    let params = json!({ "verify": false, "runs": true });
    let status = ok(call(&server, "daemon_status", params));
    let methods: Vec<&Value> = list(&status, "runs").iter().map(|r| &r["method"]).collect();
    assert_eq!(methods, ["new"], "{status:#}");
}
