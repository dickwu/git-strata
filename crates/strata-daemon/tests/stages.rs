//! `daemon_status.stages` over real requests.
mod support;

use std::time::SystemTime;

use serde_json::{Value, json};
use strata_daemon::handlers::{self, Server, Trackers};
use strata_daemon::startup::Daemon;
use support::close::{call, new_only, ok, publish};
use support::*;

fn stages(server: &Server<'_, '_>) -> Value {
    let params = json!({ "verify": false, "stages": true });
    ok(call(server, "daemon_status", params))["stages"].clone()
}

/// One session and one publish with a check go through every stage, and the
/// publish is listed with its session, its repo and the check that made it
/// slow.
#[test]
fn a_publish_records_every_stage_and_what_it_was_about() {
    let mut fx = Dfx::new();
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().checks = vec!["sleep 0.2".into()];
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new_only(&server, &["tool"]);
    std::fs::write(ws(&core, &s, "tool").join("new.txt"), b"new\n").unwrap();
    ok(publish(&server, &core, &s, "tool", &["new.txt"]));

    // Only a client that asks gets them.
    let plain = ok(call(&server, "daemon_status", json!({ "verify": false })));
    assert!(plain.get("stages").is_none(), "{plain}");

    let v = stages(&server);
    for stage in strata_types::stage::Stage::ALL {
        let count = v["totals"][stage.name()]["count"].as_u64();
        assert!(count > Some(0), "{}: {v:#}", stage.name());
    }
    // `new`, `publish` and the status above; this one has not ended.
    assert_eq!(v["operations"], 3, "{v:#}");
    let slow = v["slow"].as_array().unwrap();
    let publish = slow.iter().find(|o| o["method"] == "publish").unwrap();
    assert_eq!(publish["origin"], "request", "{publish:#}");
    assert_eq!(publish["session"], s.as_str(), "{publish:#}");
    assert_eq!(publish["repo"], "tool", "{publish:#}");
    let check = &publish["stages"]["check"];
    assert_eq!(check["count"], 1, "{publish:#}");
    let ms = |v: &Value| v.as_u64().unwrap();
    assert!(ms(&check["total_ms"]) >= 200, "{publish:#}");
    assert!(ms(&publish["elapsed_ms"]) >= ms(&check["total_ms"]));
}

/// A group of two sessions is neither's.
#[test]
fn a_publish_of_several_sessions_names_none() {
    let mut fx = Dfx::new();
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().checks = vec!["sleep 0.2".into()];
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let batches = ["one.txt", "two.txt"].map(|file| {
        let s = new_only(&server, &["tool"]);
        std::fs::write(ws(&core, &s, "tool").join(file), b"new\n").unwrap();
        let cp = checkpoint(&core, &s, "tool");
        batch(&s, "tool", cp.id, &[file])
    });
    let group = group(batches.to_vec());
    ok(call(
        &server,
        "publish",
        json!({ "group": group, "shown": {} }),
    ));

    let v = stages(&server);
    let slow = v["slow"].as_array().unwrap();
    let publish = slow.iter().find(|o| o["method"] == "publish").unwrap();
    assert_eq!(publish["session"], Value::Null, "{publish:#}");
    assert_eq!(publish["repo"], "tool", "{publish:#}");
}

/// A session is created on helper threads; what they clone is the request's.
#[test]
fn the_helpers_of_a_request_count_for_it() {
    let fx = Dfx::with(&["tool", "web"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let clones = |v: &Value| v["totals"]["clone"]["count"].as_u64().unwrap();
    new_only(&server, &["tool"]);
    let one = clones(&stages(&server));
    new_only(&server, &["tool", "web"]);
    let both = clones(&stages(&server)) - one;
    assert!(one > 0 && both > one, "one repo {one}, two repos {both}");
}

/// Counted with the stages it went through, like a request. (Only a slow one
/// is listed, as `background`: see the unit tests in `src/stages.rs`.)
#[test]
fn a_background_pass_is_an_operation_of_its_own() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let count = || {
        let v = core.stages.json();
        let git = v["totals"]["git_op"]["count"].as_u64().unwrap();
        (v["operations"].as_u64().unwrap(), git)
    };
    let (operations, git) = count();
    handlers::catch_up_pass(&d, SystemTime::now());
    let after = count();
    assert_eq!(after.0, operations + 1);
    assert!(after.1 > git, "the git calls of the pass");
}
