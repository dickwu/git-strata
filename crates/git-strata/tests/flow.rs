//! `git-strata flow` through the real CLI: dry run, the human gate and
//! resume, a failed step, an interrupt, the daemon lock client and its
//! heartbeat (against a fake daemon), `flow status` without a daemon, and
//! source scans. Steps are tiny shell scripts in the temporary HOME.

mod support;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::memory::worker::{Event, Worker};
use support::{FakeDaemon, Home, RepoSpec, Run};

fn configured() -> Home {
    let home = Home::new();
    home.write_config(&[RepoSpec {
        name: "tool",
        push: false,
        confirm: false,
        deploy_on_push: false,
    }]);
    home
}

fn with_store() -> Home {
    let home = configured();
    drop(strata_store::Store::open(&root(&home), &[]).unwrap());
    home
}

fn root(home: &Home) -> PathBuf {
    home.canon().join("root")
}

fn write_flow(home: &Home, name: &str, flow: Value) {
    let dir = home.config_dir().join("flows");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{name}.json")), flow.to_string()).unwrap();
}

fn script(home: &Home, name: &str, body: &str) {
    fs::write(home.path().join(format!("{name}.sh")), body).unwrap();
}

/// A step that runs `<home>/<name>.sh`.
fn step(name: &str, extra: Value) -> Value {
    let mut step = json!({"name": name, "run": format!("sh {{{{ home }}}}/{name}.sh")});
    for (k, v) in extra.as_object().unwrap() {
        step[k] = v.clone();
    }
    step
}

fn flow(name: &str, extra: Value, steps: Value) -> Value {
    let mut doc = json!({"schema_version": 1, "name": name, "steps": steps});
    for (k, v) in extra.as_object().unwrap() {
        doc[k] = v.clone();
    }
    doc
}

fn refusal(code: &str, reason: &str, command: &str) -> String {
    json!({"ok": false, "data": null, "error": {
        "code": code, "message": "refused", "detail": {"reason": reason, "command": command}
    }})
    .to_string()
}

fn run_json(home: &Home, run_id: &str) -> Value {
    let path = root(home)
        .join("handoff")
        .join(run_id)
        .join("flow/run.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[track_caller]
fn refused(run: &Run, code: &str, reason: &str) -> Value {
    let env = run.env();
    assert_eq!(env["ok"], false, "{run:?}");
    assert_eq!(env["error"]["code"], code, "{run:?}");
    assert_eq!(env["error"]["detail"]["reason"], reason, "{run:?}");
    env
}

#[test]
fn dry_run_merges_layers_previews_and_creates_nothing() {
    let home = configured();
    write_flow(
        &home,
        "demo",
        flow(
            "demo",
            json!({"vars": {"who": "world"}}),
            json!([
                {"name": "hello", "run": "echo {{ who }} {{ flow }}", "capture": "out"},
                {"name": "later", "command": "echo", "args": ["{{ out }}"]},
                {"name": "gone", "run": "true"},
            ]),
        ),
    );
    let data = home
        .run(&[
            "flow",
            "run",
            "demo",
            "--dry-run",
            "--var",
            "who=there",
            "--skip",
            "gone",
        ])
        .ok();
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["flow"], "demo");
    assert_eq!(data["layers"][0]["layer"], 1);
    assert_eq!(data["layers"][0]["found"], true);
    assert_eq!(data["layers"][1]["found"], false);
    assert_eq!(data["steps"][0]["preview"]["run"], "echo there demo");
    // An unknown reference stays as written.
    assert_eq!(data["steps"][1]["preview"]["args"][0], "{{ out }}");
    assert_eq!(data["steps"][2]["skipped"], true);
    assert_eq!(data["skipped"], json!(["gone"]));
    assert!(!root(&home).join("handoff").exists());

    // Unknown flows, malformed --var and invalid names are refused statically.
    let r = home.run(&["flow", "run", "absent", "--dry-run"]);
    refused(&r, "InvalidInput", "flow_invalid");
    let r = home.run(&["flow", "run", "demo", "--dry-run", "--var", "novalue"]);
    refused(&r, "InvalidInput", "flow_invalid");
    let r = home.run(&["flow", "run", "../x", "--dry-run"]);
    refused(&r, "InvalidInput", "flow_invalid");
    write_flow(
        &home,
        "loop",
        flow(
            "loop",
            json!({}),
            json!([{"name": "rev", "review_loop": {"reviewer": "x"}}]),
        ),
    );
    let r = home.run(&["flow", "run", "loop"]);
    assert_eq!(r.env()["ok"], false, "{r:?}");
    assert!(!root(&home).join("handoff").exists());
}

#[test]
fn human_gate_waits_then_resume_completes_and_status_hides_vars() {
    let home = with_store();
    let marker = home.path().join("published");
    script(&home, "prep", "echo prepared\n");
    script(
        &home,
        "publish",
        &format!(
            "if [ -f '{}' ]; then echo '{{\"ok\":true,\"data\":{{}},\"error\":null}}'; exit 0; fi\necho '{}'\nexit 1\n",
            marker.display(),
            refusal("NotTty", "not_tty", "publish"),
        ),
    );
    write_flow(
        &home,
        "release",
        flow(
            "release",
            json!({"vars": {"token": "placeholder"}}),
            json!([step("prep", json!({})), step("publish", json!({}))]),
        ),
    );
    let r = home.run(&["flow", "run", "release", "--var", "token=sekrit-value-42"]);
    let env = refused(&r, "NotTty", "flow_waiting_human");
    assert_eq!(r.code, 1, "{r:?}");
    let run_id = env["data"]["run_id"].as_str().unwrap().to_owned();
    assert_eq!(env["data"]["state"], "waiting_human");
    assert_eq!(env["error"]["detail"]["run_id"], run_id.as_str());
    assert_eq!(env["error"]["detail"]["gate"], "publish");
    assert_eq!(
        env["error"]["detail"]["resume"],
        format!("git-strata flow resume {run_id}")
    );
    assert!(
        env["error"]["detail"]["command"]
            .as_str()
            .unwrap()
            .contains("publish.sh")
    );
    assert!(!r.stdout.contains("sekrit") && !r.stderr.contains("sekrit"));
    let events: Vec<&str> = env["data"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert!(events.contains(&"flow.waiting_human"), "{events:?}");
    let dir = root(&home).join("handoff").join(&run_id);
    assert!(dir.join("flow/resolved.json").is_file());
    assert!(dir.join("manifest.json").is_file());

    // flow status: works without a daemon and never shows variable values.
    let s = home.run(&["flow", "status", &run_id]);
    let data = s.ok();
    assert!(!s.stdout.contains("sekrit"), "{s:?}");
    assert_eq!(data["runs"][0]["state"], "waiting_human");
    assert_eq!(data["runs"][0]["stale"], false);
    assert_eq!(data["runs"][0]["step"]["name"], "publish");
    assert!(data["runs"][0].get("vars").is_none());
    assert_eq!(data["locks"], Value::Null);
    assert!(data["locks_error"].is_string());
    let all = home.run(&["flow", "status", "--all"]).ok();
    assert_eq!(all["runs"].as_array().unwrap().len(), 1);

    // A different flow name with --resume is refused before anything runs.
    let r = home.run(&["flow", "run", "other", "--resume", &run_id]);
    refused(&r, "InvalidInput", "flow_mismatch");

    // Resume runs the frozen flow/resolved.json, not the current file.
    write_flow(
        &home,
        "release",
        json!({"schema_version": 1, "name": "release", "steps": "broken"}),
    );

    // The human published: resume reruns the step, which now succeeds.
    fs::write(&marker, "").unwrap();
    let r = home.run(&["flow", "resume", &run_id]);
    let data = r.ok();
    assert_eq!(data["state"], "completed");
    assert_eq!(data["run_id"], run_id.as_str());
    assert_eq!(run_json(&home, &run_id)["state"], "completed");
    let r = home.run(&["flow", "resume", &run_id]);
    refused(&r, "InvalidInput", "flow_finished");
    assert!(
        !fs::read_to_string(dir.join("flow/run.json"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_failed_step_reports_check_failed_with_its_log() {
    let home = with_store();
    script(&home, "boom", "echo failing >&2\nexit 3\n");
    write_flow(
        &home,
        "f",
        flow("f", json!({}), json!([step("boom", json!({}))])),
    );
    let r = home.run(&["flow", "run", "f"]);
    let env = refused(&r, "CheckFailed", "flow_step_failed");
    assert_eq!(env["data"]["state"], "failed");
    assert_eq!(env["error"]["detail"]["step"], "boom");
    assert_eq!(env["error"]["detail"]["exit"], 3);
    let log = env["error"]["detail"]["log"].as_str().unwrap();
    assert!(Path::new(log).is_file(), "{log}");
    let run_id = env["data"]["run_id"].as_str().unwrap();
    let r = home.run(&["flow", "resume", run_id, "--skip", "boom"]);
    refused(&r, "InvalidInput", "flow_finished");
}

#[test]
fn sigint_parks_the_run_and_resume_finishes_it() {
    let home = with_store();
    let marker = home.path().join("go");
    script(
        &home,
        "wait",
        &format!(
            "if [ -f '{}' ]; then exit 0; fi\nsleep 30\n",
            marker.display()
        ),
    );
    write_flow(
        &home,
        "w",
        flow("w", json!({}), json!([step("wait", json!({}))])),
    );
    let child = home
        .cmd(&["flow", "run", "w"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let handoff = root(&home).join("handoff");
    let deadline = Instant::now() + Duration::from_secs(20);
    let run_id = loop {
        assert!(Instant::now() < deadline, "the step never started");
        let running = fs::read_dir(&handoff).ok().and_then(|entries| {
            entries.flatten().find_map(|e| {
                let id = e.file_name().to_string_lossy().into_owned();
                let file = fs::read(e.path().join("flow/run.json")).ok()?;
                let v: Value = serde_json::from_slice(&file).ok()?;
                (v["cursor"]["pgid"].is_number()).then_some(id)
            })
        });
        if let Some(id) = running {
            break id;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // SAFETY: the child was started by this test.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    let out = Run::from(child.wait_with_output().unwrap());
    assert_eq!(out.code, 130, "{out:?}");
    let env = refused(&out, "Busy", "flow_parked");
    assert_eq!(env["error"]["detail"]["cause"], "interrupted");
    assert_eq!(run_json(&home, &run_id)["state"], "parked");

    // The interrupted step's outcome is unknown: resume needs a choice.
    fs::write(&marker, "").unwrap();
    let r = home.run(&["flow", "resume", &run_id]);
    refused(&r, "InvalidInput", "flow_resume_choice");
    let data = home
        .run(&["flow", "resume", &run_id, "--rerun", "wait"])
        .ok();
    assert_eq!(data["state"], "completed");
}

/// A fake daemon that has flow locks and answers `renew` per `lost`.
fn lock_daemon(home: &Home, lost: bool) -> FakeDaemon {
    FakeDaemon::start(&home.socket(), move |q| {
        let id = &q["id"];
        match q["method"].as_str() {
            Some("daemon_status") => {
                json!({"id": id, "ok": true, "data": {"features": ["flow.lock", "webhook.emit"]}})
            }
            Some("flow_lock") => match q["params"]["op"].as_str() {
                Some("acquire") => json!({"id": id, "ok": true, "data": {
                    "name": q["params"]["name"], "lease_id": "0123456789abcdef0123456789abcdef",
                    "ttl_s": 3, "state": "active",
                }}),
                Some("renew") if lost => json!({"id": id, "ok": false, "error": {
                    "code": "Busy", "message": "lost",
                    "detail": {"reason": "flow_lock_lost", "name": q["params"]["name"], "state": "expired"},
                }}),
                _ => json!({"id": id, "ok": true, "data": {"name": q["params"]["name"]}}),
            },
            Some("webhook_emit") => {
                json!({"id": id, "ok": true, "data": {"event_id": q["params"]["event_id"]}})
            }
            Some("flow_locks") => json!({"id": id, "ok": true, "data": {"locks": [
                {"name": "rel", "run_id": "r-k3q7xm2abc", "lease_id": "0123456789abcdef0123456789abcdef"},
            ]}}),
            _ => {
                json!({"id": id, "ok": false, "error": {"code": "Unsupported", "message": "no", "detail": {"reason": "unknown_method"}}})
            }
        }
    })
}

fn ops(daemon: &FakeDaemon) -> Vec<String> {
    daemon
        .operations()
        .iter()
        .map(|q| {
            format!(
                "{} {}",
                q["method"].as_str().unwrap_or(""),
                q["params"]["op"].as_str().unwrap_or("")
            )
            .trim()
            .to_owned()
        })
        .collect()
}

#[test]
fn locks_are_acquired_renewed_and_released_through_the_daemon() {
    let home = with_store();
    script(&home, "slow", "sleep 2.5\n");
    write_flow(
        &home,
        "l",
        flow(
            "l",
            json!({}),
            json!([step("slow", json!({"lock": "rel"}))]),
        ),
    );
    let daemon = lock_daemon(&home, false);
    let data = home.run(&["flow", "run", "l"]).ok();
    assert_eq!(data["state"], "completed");
    let ops = ops(&daemon);
    assert_eq!(
        ops.first().map(String::as_str),
        Some("flow_lock acquire"),
        "{ops:?}"
    );
    assert!(ops.iter().any(|o| o == "flow_lock renew"), "{ops:?}");
    assert_eq!(
        ops.last().map(String::as_str),
        Some("flow_lock release"),
        "{ops:?}"
    );
    let acquire = &daemon.operations()[0]["params"];
    assert_eq!(acquire["step"], "slow");
    assert_eq!(acquire["flow"], "l");
    assert_eq!(acquire["run_id"], data["run_id"]);

    // flow status shows the daemon's table without lease IDs.
    let s = home.run(&["flow", "status", "--all"]);
    let status = s.ok();
    assert_eq!(status["locks"][0]["name"], "rel");
    assert!(!s.stdout.contains("0123456789abcdef"), "{s:?}");
}

#[test]
fn a_lost_lock_parks_the_run_after_the_step() {
    let home = with_store();
    script(&home, "slow", "sleep 2.5\n");
    write_flow(
        &home,
        "l",
        flow(
            "l",
            json!({"lock": "rel", "lock_hold_secs": 0}),
            json!([step("slow", json!({})), step("never", json!({}))]),
        ),
    );
    script(&home, "never", "exit 0\n");
    let daemon = lock_daemon(&home, true);
    let r = home.run(&["flow", "run", "l"]);
    let env = refused(&r, "Busy", "flow_parked");
    assert_eq!(env["error"]["detail"]["cause"], "lock_lost");
    assert!(ops(&daemon).iter().any(|o| o == "flow_lock renew"));
}

#[test]
fn an_old_daemon_is_refused_before_the_run_exists() {
    let home = with_store();
    write_flow(
        &home,
        "l",
        flow(
            "l",
            json!({"lock": "rel"}),
            json!([{"name": "a", "run": "true"}]),
        ),
    );
    let daemon = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id": q["id"], "ok": true, "data": {"features": ["session.mark"]}}),
    );
    let r = home.run(&["flow", "run", "l"]);
    let env = refused(&r, "Unsupported", "daemon_too_old");
    assert_eq!(env["error"]["detail"]["feature"], "flow.lock");
    assert!(daemon.operations().is_empty());
    assert!(!root(&home).join("handoff").exists());
}

#[test]
fn flow_sources_never_open_a_terminal_and_clap_has_no_bypass() {
    let banned = [
        concat!("open", "pty"),
        concat!("fork", "pty"),
        concat!("posix_", "openpt"),
        concat!("login_", "tty"),
        concat!("Stdio::", "inherit"),
    ];
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = vec![crates.join("git-strata/src/flow.rs")];
    let mut dirs = vec![
        crates.join("strata-flow/src"),
        crates.join("git-strata/src/flow"),
    ];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    for file in &files {
        let text = fs::read_to_string(file).unwrap();
        for word in banned {
            assert!(!text.contains(word), "{} contains {word}", file.display());
        }
    }
    let home = Home::new();
    for args in [
        vec!["flow", "--help"],
        vec!["flow", "run", "--help"],
        vec!["flow", "status", "--help"],
        vec!["flow", "resume", "--help"],
    ] {
        let out = home.cmd(&args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{args:?}");
        assert!(
            !text.contains("--yes") && !text.contains("--force"),
            "{args:?}"
        );
    }
}

#[test]
fn transitions_are_sent_through_webhook_emit_and_overrides_only_narrow() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let home = with_store();
    let dir = home.config_dir();
    let key = dir.join("key");
    fs::write(&key, "k3y-material").unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(dir.join("config.toml"))
        .unwrap();
    for hook in ["bot", "quiet"] {
        writeln!(
            config,
            "\n[webhooks.{hook}]\nurl = \"http://127.0.0.1:9/hook\"\nsecret_file = {key:?}"
        )
        .unwrap();
    }
    drop(config);
    write_flow(
        &home,
        "n",
        flow(
            "n",
            json!({"webhooks": {"quiet": false}}),
            json!([{"name": "a", "run": "true"}]),
        ),
    );
    let daemon = lock_daemon(&home, false);
    let data = home.run(&["flow", "run", "n"]).ok();
    let run_id = data["run_id"].as_str().unwrap();
    let emits: Vec<Value> = daemon
        .operations()
        .into_iter()
        .filter(|q| q["method"] == "webhook_emit")
        .map(|q| q["params"].clone())
        .collect();
    let events: Vec<&str> = emits.iter().map(|p| p["event"].as_str().unwrap()).collect();
    assert!(events.contains(&"flow.completed"), "{events:?}");
    for p in &emits {
        assert_eq!(p["hooks"], json!(["bot"]), "{p}");
        assert_eq!(p["run_id"], run_id);
        assert_eq!(p["flow"], "n");
        assert!(
            p["event_id"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{run_id}."))
        );
        assert!(
            p["handoff_manifest"]
                .as_str()
                .unwrap()
                .ends_with("manifest.json")
        );
    }
    // Every recorded event was sent.
    let file = run_json(&home, run_id);
    assert!(
        file["transitions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["notify"] != "pending"),
        "{file}"
    );
    // A prior daemon supports webhook.emit but rejects unknown parameters.
    write_flow(
        &home,
        "old",
        flow("old", json!({}), json!([{"name":"bad","run":"exit 2"}])),
    );
    let failed = home.run(&["flow", "run", "old"]);
    let env = refused(&failed, "CheckFailed", "flow_step_failed");
    assert_eq!(env["error"]["detail"]["exit_code"], 2);
    let request = daemon
        .operations()
        .into_iter()
        .find(|q| q["method"] == "webhook_emit" && q["params"]["event"] == "flow.failed")
        .unwrap();
    assert!(request["params"].get("diagnostics").is_none());
}

#[test]
fn stopped_flow_survives_a_legacy_webhook_parser_after_the_feature_probe() {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    for (parser_refusal, lost_reply, lost_fallback) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let home = with_store();
        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(home.config_dir().join("config.toml"))
            .unwrap();
        writeln!(
            config,
            "\n[webhooks.bot]\nurl = \"http://127.0.0.1:9/hook\"\nsecret_env = \"STRATA_TEST_KEY\""
        )
        .unwrap();
        drop(config);
        write_flow(
            &home,
            "stop",
            flow("stop", json!({}), json!([{"name":"bad","run":"exit 2"}])),
        );
        let drop_first = AtomicBool::new(lost_reply);
        let drop_fallback = AtomicBool::new(lost_fallback);
        let daemon = FakeDaemon::start(&home.socket(), move |q| {
            let id = &q["id"];
            if q["method"] == "daemon_status" {
                return json!({"id":id,"ok":true,"data":{"features":[
                    "webhook.emit", "webhook.flow_diagnostics", "envelope.request_id"
                ]}});
            }
            assert_eq!(q["method"], "webhook_emit");
            if drop_first.swap(false, Ordering::SeqCst) {
                return Value::Null;
            }
            if q["params"].get("diagnostics").is_some() {
                let message = "webhook_emit: unknown field `diagnostics`, expected one of `event`, `event_id`";
                let error = if parser_refusal {
                    json!({"rpc":"Failed", "message":message})
                } else {
                    // An application failure with identical normalized text
                    // and detail is not evidence of a parser refusal.
                    json!({"code":"InvalidInput","message":message,"detail":{
                        "reason":"rpc_failed","rpc":"Failed","method":"webhook_emit"
                    }})
                };
                return json!({"id":id,"ok":false,"error":error});
            }
            if drop_fallback.swap(false, Ordering::SeqCst) {
                return Value::Null;
            }
            json!({"id":id,"ok":true,"data":{"event_id":q["params"]["event_id"]}})
        });
        let out = home.run(&["flow", "run", "stop"]);
        let result = refused(&out, "CheckFailed", "flow_step_failed");
        let requests = daemon.operations();
        assert_eq!(
            requests.len(),
            1 + usize::from(parser_refusal) + usize::from(lost_fallback),
            "{requests:#?}"
        );
        assert_eq!(requests[0]["params"]["diagnostics"]["exit_code"], 2);
        let run = run_json(&home, result["data"]["run_id"].as_str().unwrap());
        let sent = &run["transitions"].as_array().unwrap().last().unwrap()["notify"];
        if lost_reply {
            // A later refusal cannot prove the original write did not run.
            // The transport may retry only with identical params and ID.
            assert_eq!(sent, "pending");
            assert_eq!(requests[0]["request_id"], requests[1]["request_id"]);
            assert_eq!(requests[0]["params"], requests[1]["params"]);
        } else if parser_refusal {
            assert_eq!(sent, "sent");
            let mut original = requests[0]["params"].clone();
            original.as_object_mut().unwrap().remove("diagnostics");
            assert_eq!(original, requests[1]["params"]);
            assert_ne!(requests[0]["request_id"], requests[1]["request_id"]);
            if lost_fallback {
                // A transport retry of the fallback uses the same durable
                // request and event IDs. No second logical event is created.
                assert_eq!(requests[1]["request_id"], requests[2]["request_id"]);
                assert_eq!(original, requests[2]["params"]);
            }
        } else {
            assert_eq!(sent, "pending");
        }
    }
}

#[test]
fn a_waiting_run_holds_its_flow_lock_suspended_and_abort_releases_it() {
    let home = with_store();
    script(
        &home,
        "publish",
        &format!(
            "echo '{}'\nexit 1\n",
            refusal("NotTty", "not_tty", "publish")
        ),
    );
    write_flow(
        &home,
        "g",
        flow(
            "g",
            json!({"lock": "rel", "lock_hold_secs": 600}),
            json!([step("publish", json!({}))]),
        ),
    );
    let daemon = lock_daemon(&home, false);
    let r = home.run(&["flow", "run", "g"]);
    let env = refused(&r, "NotTty", "flow_waiting_human");
    let run_id = env["data"]["run_id"].as_str().unwrap().to_owned();
    assert_eq!(ops(&daemon), vec!["flow_lock acquire", "flow_lock suspend"]);
    let suspend = &daemon.operations()[1]["params"];
    assert_eq!(suspend["ttl_s"], 600);
    assert_eq!(suspend["lease_id"], "0123456789abcdef0123456789abcdef");

    let r = home.run(&["flow", "resume", &run_id, "--abort"]);
    let env = refused(&r, "CheckFailed", "flow_failed");
    assert_eq!(env["error"]["detail"]["cause"], "aborted");
    assert_eq!(env["data"]["state"], "failed");
    let ops = ops(&daemon);
    assert_eq!(
        ops.last().map(String::as_str),
        Some("flow_lock release"),
        "{ops:?}"
    );
    let release = daemon.operations().last().unwrap()["params"].clone();
    assert_eq!(release["run_id"], run_id.as_str());
}

#[test]
fn a_session_flow_runs_in_the_workspace_under_a_real_daemon_lock() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    let out = live.home.path().join("where");
    write_flow(
        &live.home,
        "ws",
        flow(
            "ws",
            json!({"repo": "tool", "lock": "rel"}),
            json!([{
                "name": "where", "repo": "tool",
                "run": format!("pwd -P > '{}'", out.display()),
            }]),
        ),
    );
    live.serve(|_| {
        let session = live.new_session("PROJ-7", "tool");
        let data = live
            .run(&["flow", "run", "ws", "--session", session.as_str()])
            .ok();
        assert_eq!(data["state"], "completed");
        let ws = fs::canonicalize(live.ws(&session, "tool")).unwrap();
        assert_eq!(
            fs::read_to_string(&out).unwrap().trim_end(),
            ws.to_str().unwrap()
        );
        let status = live
            .run(&["flow", "status", "--session", session.as_str()])
            .ok();
        assert_eq!(status["runs"].as_array().unwrap().len(), 1);
        assert_eq!(status["runs"][0]["session"], session.as_str());
        assert_eq!(status["locks"], json!([]));
    });
    let methods = live.requests.lock().unwrap().clone();
    assert!(methods.iter().any(|m| m == "flow_lock"), "{methods:?}");
}

/// A fake daemon whose `deps_list` reports `proposals` for every repo.
fn deps_daemon(home: &Home, proposals: Value) -> FakeDaemon {
    FakeDaemon::start(&home.socket(), move |q| {
        let id = &q["id"];
        match q["method"].as_str() {
            Some("daemon_status") => {
                json!({"id": id, "ok": true, "data": {"features": ["flow.lock", "webhook.emit"]}})
            }
            Some("deps_list") => {
                json!({"id": id, "ok": true, "data": {"proposals": proposals.clone()}})
            }
            _ => {
                json!({"id": id, "ok": false, "error": {"code": "Unsupported", "message": "no", "detail": {"reason": "unknown_method"}}})
            }
        }
    })
}

#[test]
fn a_deps_gate_waits_for_approval_and_passes_once_nothing_is_pending() {
    let home = with_store();
    write_flow(
        &home,
        "gate",
        flow(
            "gate",
            json!({}),
            json!([
                {"name": "deps-gate", "gate": "deps", "scope": "repo", "repos": ["tool"]},
                {"name": "after", "run": "true"},
            ]),
        ),
    );
    // Extra fields of the reply are ignored; AwaitingPublish does not block.
    let pending = json!([
        {"id": 612, "repo": "tool", "origin": {"kind": "Main"}, "state": {"kind": "Pending"},
         "from": "x", "created": "2026-12-18T10:00:00Z"},
        {"id": 613, "repo": "tool", "origin": {"kind": "Session", "session": "s-zdlxo47f"},
         "state": {"kind": "AwaitingPublish"}},
    ]);
    let daemon = deps_daemon(&home, pending);
    let r = home.run(&["flow", "run", "gate"]);
    let env = refused(&r, "NotTty", "flow_waiting_human");
    let run_id = env["data"]["run_id"].as_str().unwrap().to_owned();
    let detail = &env["error"]["detail"];
    assert_eq!(detail["cause"], "deps_pending");
    assert_eq!(detail["gate"], "deps_approve");
    assert_eq!(detail["command"], "git-strata deps approve 612");
    assert_eq!(detail["step"], "deps-gate");
    let file = run_json(&home, &run_id);
    assert_eq!(file["wait"]["proposals"], json!([612]));
    let listed: Vec<Value> = daemon
        .operations()
        .into_iter()
        .filter(|q| q["method"] == "deps_list")
        .map(|q| q["params"].clone())
        .collect();
    assert_eq!(listed, [json!({"repo": "tool"})]);

    // Still pending on resume: waiting again.
    let r = home.run(&["flow", "resume", &run_id]);
    refused(&r, "NotTty", "flow_waiting_human");
    drop(daemon);

    // Daemon down: the read-only store has no open proposal, and the run
    // asks it for 612 by ID too; there is none, so the gate passes.
    let r = home.run(&["flow", "resume", &run_id]);
    let data = r.ok();
    assert_eq!(data["state"], "completed", "{r:?}");
    let file = run_json(&home, &run_id);
    assert_eq!(file["steps"][0]["reason"], "deps_approved");
}

/// Where a repo takes new dependencies without asking, their proposal says
/// "pending" until the last session has them, which may be never. Nobody has
/// to approve it, so the gate waits only while they are not installed.
#[test]
fn a_deps_gate_passes_what_needs_no_approval() {
    let gate = json!([{"name": "deps-gate", "gate": "deps", "scope": "repo", "repos": ["tool"]}]);
    let (installed, missing) = ("1".repeat(64), "2".repeat(64));
    let set = strata_types::DepsSet {
        id: installed.clone().try_into().unwrap(),
        repo: "tool".to_owned().try_into().unwrap(),
        inputs_hash: "0".repeat(64),
        platform: "darwin-arm64".into(),
        toolchain: "none".into(),
        dirs: vec![],
    };
    for (mode, to, passes) in [
        (json!("apply"), &installed, true),
        (json!("apply"), &missing, false),
        (json!("confirm"), &installed, false),
        (Value::Null, &installed, false),
    ] {
        let home = configured();
        let store = strata_store::Store::open(&root(&home), &[]).unwrap();
        let (origin, at) = (
            strata_store::DepsOrigin::Empty,
            std::time::SystemTime::now(),
        );
        store.record_deps_set(&set, origin, None, at).unwrap();
        drop(store);
        write_flow(&home, "gate", flow("gate", json!({}), gate.clone()));
        let mut row = json!({
            "id": 612, "repo": "tool", "origin": {"kind": "Main"},
            "state": {"kind": "Pending"}, "to": to,
        });
        if !mode.is_null() {
            row["mode"] = mode;
        }
        let _daemon = deps_daemon(&home, json!([row]));
        let r = home.run(&["flow", "run", "gate"]);
        if passes {
            assert_eq!(r.ok()["state"], "completed", "{row}: {r:?}");
        } else {
            refused(&r, "NotTty", "flow_waiting_human");
        }
    }
}

#[test]
fn a_review_loop_publishes_verdicts_through_handoff_verdict() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    // Round 1 asks for changes, round 2 approves; fix records its inputs.
    script(
        &live.home,
        "review",
        r#"bin=$1; run=$2; round=$3
status=approved
[ "$round" = 1 ] && status=changes_requested
printf 'finding in round %s\n' "$round" > "$4"
"$bin" handoff verdict --run "$run" --review "$round:code" --status "$status" --blocking 1 --summary "round $round" >/dev/null
"#,
    );
    let fixed = live.home.path().join("fixed");
    script(
        &live.home,
        "fix",
        &format!("echo \"$1 $2 $(cat \"$3\")\" >> '{}'\n", fixed.display()),
    );
    write_flow(
        &live.home,
        "rev",
        flow(
            "rev",
            json!({"repo": "tool"}),
            json!([{
                "name": "review",
                "review_loop": {
                    "scope": "code",
                    "review": {"run": "sh {{ home }}/review.sh {{ strata_bin }} {{ run_id }} {{ review.round }} {{ review.findings }}"},
                    "fix": {"run": "sh {{ home }}/fix.sh {{ review.round }} {{ review.status }} {{ review.findings }}"},
                },
            }]),
        ),
    );
    live.serve(|_| {
        let session = live.new_session("PROJ-8", "tool");
        let r = live.run(&["flow", "run", "rev", "--session", session.as_str()]);
        let data = r.ok();
        assert_eq!(data["state"], "completed", "{r:?}");
        let run_id = data["run_id"].as_str().unwrap();
        assert_eq!(
            fs::read_to_string(&fixed).unwrap(),
            "1 changes_requested finding in round 1\n"
        );
        let dir = PathBuf::from(data["handoff_dir"].as_str().unwrap()).join("reviews");
        assert!(dir.parent().unwrap().ends_with(run_id));
        let request: Value =
            serde_json::from_slice(&fs::read(dir.join("r2-code/request.json")).unwrap()).unwrap();
        assert_eq!(request["target"]["session"], session.as_str());
        assert_eq!(
            request["previous"]["verdict"],
            "reviews/r1-code/verdict.json"
        );
        let ws = live.ws(&session, "tool");
        assert_eq!(
            fs::canonicalize(
                request["target"]["repos"]["tool"]["workspace"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
            fs::canonicalize(ws).unwrap()
        );
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("../manifest.json")).unwrap()).unwrap();
        let reviews: Vec<(&str, &str)> = manifest["reviews"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["dir"].as_str().unwrap(), r["status"].as_str().unwrap()))
            .collect();
        assert_eq!(
            reviews,
            [("r1-code", "changes_requested"), ("r2-code", "approved")]
        );
    });
}

fn wait_for_state(
    live: &support::live::Live,
    run_id: &str,
    want: &[&str],
    timeout: std::time::Duration,
) -> Value {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let status = live.run(&["flow", "status", run_id]).ok();
        let state = status["runs"][0]["state"].as_str().unwrap_or("");
        if want.contains(&state) {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {run_id} to reach {want:?}; last status: {status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}

#[test]
fn detach_returns_immediately_and_child_completes_with_runner_log() {
    let live = support::live::Live::new(
        &["tool"],
        &[(
            "a.txt", b"a
",
        )],
    );
    let marker = live.home.path().join("detached_done");
    write_flow(
        &live.home,
        "bg",
        flow(
            "bg",
            json!({"repo": "tool"}),
            json!([{
                "name": "work",
                "run": format!("echo hello-detached; touch '{}'", marker.display()),
            }]),
        ),
    );
    live.serve(|_| {
        let launched = live.run(&["flow", "run", "bg", "--detach"]).ok();
        assert_eq!(launched["detached"], true);
        assert_eq!(launched["state"], "queued");
        let run_id = launched["run_id"].as_str().unwrap().to_owned();
        let log_path = PathBuf::from(launched["log"].as_str().unwrap());
        assert!(log_path.ends_with("runner.log"));

        wait_for_state(
            &live,
            &run_id,
            &["completed"],
            std::time::Duration::from_secs(15),
        );
        assert!(marker.exists(), "detached step should have created marker");
        let log = fs::read_to_string(&log_path).unwrap();
        assert!(
            log.contains(&run_id),
            "runner.log should record detached run output: {log:?}"
        );
    });
}

#[test]
fn queue_serializes_detached_runs_fifo_and_status_exposes_queue_and_holder() {
    let live = support::live::Live::new(
        &["tool"],
        &[(
            "a.txt", b"a
",
        )],
    );
    let order_log = live.home.path().join("order.log");
    let started1 = live.home.path().join("started1");
    let release1 = live.home.path().join("release1");
    write_flow(
        &live.home,
        "first",
        flow(
            "first",
            json!({"repo": "tool", "lock": "build"}),
            json!([{
                "name": "hold",
                "run": format!(
                    "echo 1-start >> '{0}'; touch '{1}'; while [ ! -f '{2}' ]; do sleep 0.05; done; echo 1-end >> '{0}'",
                    order_log.display(),
                    started1.display(),
                    release1.display(),
                ),
            }]),
        ),
    );
    write_flow(
        &live.home,
        "second",
        flow(
            "second",
            json!({"repo": "tool", "lock": "build"}),
            json!([{
                "name": "append",
                "run": format!("echo 2 >> '{}'", order_log.display()),
            }]),
        ),
    );
    write_flow(
        &live.home,
        "third",
        flow(
            "third",
            json!({"repo": "tool", "lock": "build"}),
            json!([{
                "name": "append",
                "run": format!("echo 3 >> '{}'", order_log.display()),
            }]),
        ),
    );

    live.serve(|_| {
        let r1 = live
            .run(&["flow", "run", "first", "--detach", "--queue"])
            .ok()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !started1.exists() {
            assert!(std::time::Instant::now() < deadline, "run 1 did not start");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let r2 = live
            .run(&["flow", "run", "second", "--detach", "--queue"])
            .ok()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        // Wait until r2 appears in the daemon's queue before launching r3 so FIFO order is deterministic.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let st = live.run(&["flow", "status", "--all"]).ok();
            let q = st["queues"].as_array().cloned().unwrap_or_default();
            if q.iter().any(|entry| {
                entry["name"] == "build"
                    && entry["waiters"]
                        .as_array()
                        .is_some_and(|w| w.iter().any(|x| x["run_id"] == r2))
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "r2 did not enqueue: {st}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let r3 = live
            .run(&["flow", "run", "third", "--detach", "--queue"])
            .ok()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            let st = live.run(&["flow", "status", "--all"]).ok();
            let waiters = st["queues"]
                .as_array()
                .and_then(|arr| arr.iter().find(|q| q["name"] == "build"))
                .and_then(|q| q["waiters"].as_array());
            if waiters.is_some_and(|w| w.len() == 2) {
                break st;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "r3 did not enqueue: {st}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };

        // Verify flow status exposes holder + ordered queue + per-run queue enrichment.
        assert_eq!(status["locks"][0]["name"], "build");
        assert_eq!(status["locks"][0]["run_id"], r1);
        let waiters = status["queues"][0]["waiters"].as_array().unwrap();
        assert_eq!(waiters[0]["run_id"], r2);
        assert_eq!(waiters[0]["position"], 1);
        assert_eq!(waiters[1]["run_id"], r3);
        assert_eq!(waiters[1]["position"], 2);
        let r2_entry = status["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["run_id"] == r2)
            .unwrap();
        assert_eq!(r2_entry["state"], "queued");
        assert_eq!(r2_entry["stale"], false);
        assert_eq!(r2_entry["queue"]["position"], 1);
        assert_eq!(r2_entry["queue"]["holder"]["run_id"], r1);

        // Release r1 -> r2 then r3 complete in strict FIFO order.
        fs::write(
            &release1, b"go
",
        )
        .unwrap();
        wait_for_state(
            &live,
            &r1,
            &["completed"],
            std::time::Duration::from_secs(15),
        );
        wait_for_state(
            &live,
            &r2,
            &["completed"],
            std::time::Duration::from_secs(15),
        );
        wait_for_state(
            &live,
            &r3,
            &["completed"],
            std::time::Duration::from_secs(15),
        );

        let lines: Vec<String> = fs::read_to_string(&order_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines, vec!["1-start", "1-end", "2", "3"]);
    });
}

#[test]
fn cancel_dequeues_queued_run_and_stops_running_detached_run() {
    let live = support::live::Live::new(
        &["tool"],
        &[(
            "a.txt", b"a
",
        )],
    );
    let started = live.home.path().join("slow_started");
    write_flow(
        &live.home,
        "slow",
        flow(
            "slow",
            json!({"repo": "tool", "lock": "cancel-lock"}),
            json!([{
                "name": "sleep",
                "run": format!("touch '{}'; sleep 30", started.display()),
            }]),
        ),
    );

    live.serve(|_| {
        let r1 = live
            .run(&["flow", "run", "slow", "--detach", "--queue"])
            .ok()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "r1 did not start");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let r2 = live
            .run(&["flow", "run", "slow", "--detach", "--queue"])
            .ok()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let st = live.run(&["flow", "status", "--all"]).ok();
            let queued = st["queues"]
                .as_array()
                .and_then(|arr| arr.iter().find(|q| q["name"] == "cancel-lock"))
                .and_then(|q| q["waiters"].as_array())
                .is_some_and(|w| w.iter().any(|x| x["run_id"] == r2));
            if queued {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "r2 did not enqueue: {st}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // Cancel queued r2 first.
        let c2 = live.run(&["flow", "cancel", &r2]).ok();
        assert_eq!(c2["state"], "canceled");
        let st_after_c2 = live.run(&["flow", "status", "--all"]).ok();
        assert_eq!(st_after_c2["queues"], json!([]));
        assert_eq!(
            live.run(&["flow", "status", &r2]).ok()["runs"][0]["state"],
            "canceled"
        );

        // Cancel running detached r1.
        let c1 = live.run(&["flow", "cancel", &r1]).ok();
        assert_eq!(c1["state"], "canceled");
        assert!(c1["signaled_pid"].as_u64().is_some());
        assert_eq!(
            live.run(&["flow", "status", &r1]).ok()["runs"][0]["state"],
            "canceled"
        );
        let st_after_c1 = live.run(&["flow", "status", "--all"]).ok();
        assert_eq!(st_after_c1["locks"], json!([]));
    });
}

#[test]
fn queue_flag_refuses_daemon_without_flow_queue_feature() {
    let home = with_store();
    write_flow(
        &home,
        "queued",
        flow(
            "queued",
            json!({"lock": "build"}),
            json!([step("one", json!({}))]),
        ),
    );
    let _daemon = FakeDaemon::start(&home.socket(), |q| {
        let id = &q["id"];
        if q["method"] == "daemon_status" {
            json!({"id": id, "ok": true, "data": {"features": ["flow.lock"]}})
        } else {
            panic!("unexpected rpc: {q}");
        }
    });
    let r = home.run(&["flow", "run", "queued", "--queue"]);
    let env = refused(&r, "Unsupported", "daemon_too_old");
    assert_eq!(env["error"]["detail"]["feature"], "flow.queue");
}
fn cli_run_json(home: &Home, run_id: &str) -> Value {
    run_json(home, run_id)
}

fn spawn_marker_child(home: &Home, secs: &str) -> std::process::Child {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "sleep {secs}; touch '{}'",
            home.path().join("child_exited").display()
        ))
        .spawn()
        .unwrap()
}

#[test]
fn wait_pid_waits_until_the_process_exits_then_runs_step_1() {
    let home = with_store();
    let marker = home.path().join("step_ran");
    write_flow(
        &home,
        "wp",
        flow(
            "wp",
            json!({}),
            json!([{"name": "one", "run": format!("test -f '{}' || exit 9; touch '{}'", home.path().join("child_exited").display(), marker.display())}]),
        ),
    );
    let mut child = spawn_marker_child(&home, "1.5");
    let pid = child.id().to_string();
    let began = Instant::now();
    let out = home.run(&["flow", "run", "wp", "--wait-pid", &pid]).ok();
    let _ = child.wait();
    assert_eq!(out["state"], "completed");
    assert!(marker.exists());
    assert!(began.elapsed() >= Duration::from_millis(1000));
    let file = cli_run_json(&home, out["run_id"].as_str().unwrap());
    assert_eq!(file["prewait"]["phase"], "done");
    assert_eq!(file["prewait"]["wait_pid"]["pid"], child.id());
    assert!(file["prewait"]["wait_pid"]["start"].is_string());
    assert!(file["prewait"]["wait_pid"]["identity"].is_string());
}

#[test]
fn wait_pid_that_already_exited_proceeds_and_zero_is_refused() {
    let home = with_store();
    write_flow(
        &home,
        "wp",
        flow("wp", json!({}), json!([{"name": "one", "run": "true"}])),
    );
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let out = home
        .run(&[
            "flow",
            "run",
            "wp",
            "--wait-pid",
            &pid.to_string(),
            "--settle-secs",
            "30",
        ])
        .ok();
    assert_eq!(out["state"], "completed");
    let file = cli_run_json(&home, out["run_id"].as_str().unwrap());
    assert_eq!(file["prewait"]["wait_pid"]["gone_at_start"], true);
    let bad = home.run(&["flow", "run", "wp", "--wait-pid", "0"]);
    assert_ne!(bad.code, 0);
}

#[test]
fn detach_with_wait_pid_persists_the_target_and_waits() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    let marker = live.home.path().join("step_ran");
    write_flow(
        &live.home,
        "wp",
        flow(
            "wp",
            json!({"repo": "tool"}),
            json!([{"name": "one", "run": format!("test -f '{}' || exit 9; touch '{}'", live.home.path().join("child_exited").display(), marker.display())}]),
        ),
    );
    live.serve(|_| {
        let mut child = spawn_marker_child(&live.home, "3");
        let pid = child.id().to_string();
        let launched = live
            .run(&["flow", "run", "wp", "--detach", "--wait-pid", &pid])
            .ok();
        let run_id = launched["run_id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = live.run(&["flow", "status", &run_id]).ok();
            if st["runs"][0]["prewait"]["phase"] == "wait_pid" {
                assert_eq!(st["runs"][0]["prewait"]["wait_pid"]["pid"], child.id());
                break;
            }
            assert!(Instant::now() < deadline, "never entered wait_pid: {st}");
            std::thread::sleep(Duration::from_millis(80));
        }
        assert!(!marker.exists(), "step 1 ran before the pid exited");
        let _ = child.wait();
        wait_for_state(&live, &run_id, &["completed"], Duration::from_secs(15));
        assert!(marker.exists());
    });
}

#[test]
fn cancel_while_detached_prewait_cancels_the_run() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    write_flow(
        &live.home,
        "wp",
        flow(
            "wp",
            json!({"repo": "tool"}),
            json!([{"name": "one", "run": "touch '{{ home }}/ran'"}]),
        ),
    );
    live.serve(|_| {
        let mut child = spawn_marker_child(&live.home, "60");
        let pid = child.id().to_string();
        let launched = live
            .run(&["flow", "run", "wp", "--detach", "--wait-pid", &pid])
            .ok();
        let run_id = launched["run_id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = live.run(&["flow", "status", &run_id]).ok();
            if st["runs"][0]["prewait"]["phase"] == "wait_pid" {
                break;
            }
            assert!(Instant::now() < deadline, "never entered wait_pid: {st}");
            std::thread::sleep(Duration::from_millis(80));
        }
        let c = live.run(&["flow", "cancel", &run_id]).ok();
        assert_eq!(c["state"], "canceled");
        let _ = child.kill();
        let _ = child.wait();
        assert!(!live.home.path().join("ran").exists());
    });
}

#[test]
fn wait_until_is_polled_by_the_cli_before_step_1() {
    let home = with_store();
    let flag = home.path().join("ready");
    let marker = home.path().join("step_ran");
    write_flow(
        &home,
        "wu",
        flow(
            "wu",
            json!({"wait_until": {"command": format!("test -f '{}'", flag.display()), "interval_secs": 1}}),
            json!([{"name": "one", "run": format!("touch '{}'", marker.display())}]),
        ),
    );
    let flag2 = flag.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(2500));
        fs::write(flag2, b"1").unwrap();
    });
    let out = home.run(&["flow", "run", "wu"]).ok();
    t.join().unwrap();
    assert_eq!(out["state"], "completed");
    assert!(marker.exists());
    let file = cli_run_json(&home, out["run_id"].as_str().unwrap());
    assert_eq!(file["prewait"]["phase"], "done");
    assert!(file["prewait"]["probes"].as_u64().unwrap() >= 2);
}

fn eventually(secs: u64, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "not within {secs} s: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A `run.json` of the daemon fixture, whose root is not under HOME.
fn live_run_json(live: &support::live::Live, run_id: &str) -> Value {
    let path = live.root.join("handoff").join(run_id).join("flow/run.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn spawn(home: &Home, args: &[&str]) -> Child {
    home.cmd(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// What the child printed; it has `secs` to finish.
#[track_caller]
fn finish(mut child: Child, secs: u64) -> Run {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut finished = false;
    while !finished && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        finished = child.try_wait().unwrap().is_some();
    }
    if !finished {
        child.kill().unwrap();
    }
    let out = Run::from(child.wait_with_output().unwrap());
    assert!(finished, "still running after {secs} s: {out:?}");
    out
}

fn terminate(child: &Child) {
    // SAFETY: the child was started by this test and not waited for yet.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
}

/// A shell loop that ends once `file` exists, or after 30 s.
fn until_exists(file: &Path) -> String {
    format!(
        "n=0; while [ ! -f '{}' ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done",
        file.display()
    )
}

/// The only run under `<root>/handoff`, once its `run.json` exists.
fn only_run(home: &Home) -> Option<String> {
    let entries = fs::read_dir(root(home).join("handoff")).ok()?;
    entries.flatten().find_map(|e| {
        let written = e.path().join("flow/run.json").is_file();
        written.then(|| e.file_name().to_string_lossy().into_owned())
    })
}

/// Every file of the run's `flow/` directory with its contents.
fn flow_files(home: &Home, run_id: &str) -> Vec<(String, String)> {
    let dir = root(home).join("handoff").join(run_id).join("flow");
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name, fs::read_to_string(e.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// As the runner sees it: also while members are dead but not reaped yet, which
/// is what `EPERM` means here.
fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    let rc = unsafe { libc::killpg(pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// A fake daemon with a lock queue: `enqueue(n)` is its reply to poll `n`.
fn queue_daemon(home: &Home, enqueue: impl Fn(usize) -> Value + Send + 'static) -> FakeDaemon {
    let polls = AtomicUsize::new(0);
    FakeDaemon::start(&home.socket(), move |q| {
        let data = match (q["method"].as_str(), q["params"]["op"].as_str()) {
            (Some("daemon_status"), _) => json!({"features": [
                "flow.lock", "flow.queue", "envelope.client", "envelope.request_id",
            ]}),
            (_, Some("enqueue")) => enqueue(polls.fetch_add(1, Ordering::SeqCst)),
            (_, Some("acquire")) => json!({
                "lease_id": "0123456789abcdef0123456789abcdef", "ttl_s": 120,
            }),
            _ => json!({}),
        };
        json!({"id": q["id"], "ok": true, "data": data})
    })
}

fn its_turn(yes: bool) -> Value {
    json!({
        "position": 1, "promoted": yes, "can_claim": yes,
        "ready_in_ms": yes.then_some(0),
    })
}

fn enqueues(daemon: &FakeDaemon) -> Vec<Value> {
    let mut all = daemon.operations();
    all.retain(|q| q["params"]["op"] == "enqueue");
    all
}

/// A flow of one step `one` under the flow lock `rel`.
fn write_locked_flow(home: &Home, name: &str, run: &str) {
    let steps = json!([{"name": "one", "run": run}]);
    write_flow(home, name, flow(name, json!({"lock": "rel"}), steps));
}

#[test]
fn a_detached_runner_that_cannot_start_is_reported_and_leaves_a_stale_run() {
    let home = with_store();
    write_locked_flow(&home, "bg", "true");
    // The daemon changes between the parent's look at it and the child's.
    let probes = AtomicUsize::new(0);
    let _daemon = FakeDaemon::start(&home.socket(), move |q| {
        let features = match probes.fetch_add(1, Ordering::SeqCst) {
            0 => json!(["flow.lock"]),
            _ => json!([]),
        };
        json!({"id": q["id"], "ok": true, "data": {"features": features}})
    });
    let r = home.run(&["flow", "run", "bg", "--detach"]);
    let env = refused(&r, "Unsupported", "daemon_too_old");
    assert_eq!(env["error"]["detail"]["feature"], "flow.lock");
    assert_eq!(env["data"]["state"], "queued");
    let log = fs::read_to_string(env["data"]["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("daemon_too_old"), "{log}");

    let run_id = env["data"]["run_id"].as_str().unwrap();
    let status = home.run(&["flow", "status", run_id]).ok();
    assert_eq!(status["runs"][0]["state"], "queued");
    assert_eq!(status["runs"][0]["stale"], true);
    let canceled = home.run(&["flow", "cancel", run_id]).ok();
    assert_eq!(canceled["state"], "canceled");
}

#[test]
fn a_detached_run_does_not_keep_its_launch_session_in_use() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    let started = live.home.path().join("started");
    let go = live.home.path().join("go");
    let run = format!("touch '{}'; {}", started.display(), until_exists(&go));
    write_flow(
        &live.home,
        "bg",
        flow("bg", json!({}), json!([{"name": "work", "run": run}])),
    );
    live.serve(|_| {
        let session = live.new_session("PROJ-7", "tool");
        let ws = live.ws(&session, "tool");
        let launched = live.run_in(&ws, &["flow", "run", "bg", "--detach"]).ok();
        eventually(10, "the step starts", || started.exists());
        live.run(&["rm", "--session", session.as_str()]).ok();
        assert!(!ws.exists());
        fs::write(&go, "").unwrap();
        let run_id = launched["run_id"].as_str().unwrap();
        wait_for_state(&live, run_id, &["completed"], Duration::from_secs(15));
    });
}

#[test]
fn a_detached_runner_does_not_keep_the_callers_descriptors_open() {
    let home = with_store();
    let go = home.path().join("go");
    write_flow(
        &home,
        "bg",
        flow(
            "bg",
            json!({}),
            json!([{"name": "work", "run": until_exists(&go)}]),
        ),
    );
    let mut cmd = home.cmd(&["flow", "run", "bg", "--detach"]);
    // `3>&1`, on the first free descriptor from 3 up.
    // SAFETY: fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| match libc::fcntl(1, libc::F_DUPFD, 3) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    // Reads stdout until every copy of it is closed.
    let launched = Run::from(cmd.output().unwrap()).ok();
    let run_id = launched["run_id"].as_str().unwrap();
    assert_ne!(
        run_json(&home, run_id)["state"],
        "completed",
        "the caller waited for the whole run"
    );
    fs::write(&go, "").unwrap();
    eventually(15, "the run completes", || {
        run_json(&home, run_id)["state"] == "completed"
    });
}

#[test]
fn cancel_outlasts_a_step_that_ignores_sigterm_and_can_be_repeated() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    let started = live.home.path().join("started");
    write_locked_flow(
        &live.home,
        "stubborn",
        &format!(
            "trap '' TERM; touch '{}'; {}",
            started.display(),
            until_exists(&live.home.path().join("never"))
        ),
    );
    live.serve(|_| {
        let launched = live.run(&["flow", "run", "stubborn", "--detach"]).ok();
        let run_id = launched["run_id"].as_str().unwrap();
        let mut pgid = None;
        eventually(10, "the step ignores SIGTERM", || {
            pgid = live_run_json(&live, run_id)["cursor"]["pgid"].as_i64();
            started.exists() && pgid.is_some()
        });
        let pgid = pgid.unwrap() as i32;
        let canceled = live.run(&["flow", "cancel", run_id]).ok();
        assert_eq!(canceled["state"], "canceled");
        assert!(!group_alive(pgid), "the step outlived the cancel");
        let step = live_run_json(&live, run_id)["steps"][0].clone();
        assert_eq!(step["status"], "failed");
        assert_eq!(step["reason"], "interrupted");
        let status = live.run(&["flow", "status", "--all"]).ok();
        assert_eq!(status["locks"], json!([]));

        let again = live.run(&["flow", "cancel", run_id]).ok();
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(again["state"], "canceled");
        assert_eq!(keys(&again), keys(&canceled));
        assert_eq!(again["signaled_pid"], Value::Null);
    });
}

#[test]
fn cancel_is_refused_while_the_step_of_a_dead_runner_still_runs() {
    let home = with_store();
    let go = home.path().join("go");
    write_flow(
        &home,
        "w",
        flow(
            "w",
            json!({}),
            json!([{"name": "work", "run": until_exists(&go)}]),
        ),
    );
    let mut runner = home
        .cmd(&["flow", "run", "w"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut step = None;
    eventually(20, "the step starts", || {
        step = only_run(&home).and_then(|id| {
            let pgid = run_json(&home, &id)["cursor"]["pgid"].as_i64()?;
            Some((id, pgid as i32))
        });
        step.is_some()
    });
    let (run_id, pgid) = step.unwrap();
    runner.kill().unwrap();
    runner.wait().unwrap();

    let before = flow_files(&home, &run_id);
    let r = home.run(&["flow", "cancel", &run_id]);
    let env = refused(&r, "Busy", "flow_step_still_running");
    assert_eq!(env["error"]["detail"]["pgid"], pgid);
    assert_eq!(
        flow_files(&home, &run_id),
        before,
        "a refused cancel writes nothing"
    );
    // SAFETY: signal 0 only checks that the group exists.
    assert_eq!(unsafe { libc::killpg(pgid, 0) }, 0, "the step still runs");

    fs::write(&go, "").unwrap();
    eventually(10, "the step ends", || !group_alive(pgid));
    let canceled = home.run(&["flow", "cancel", &run_id]).ok();
    assert_eq!(canceled["state"], "canceled");
}

#[test]
fn cancel_needs_the_daemon_to_free_a_suspended_lock() {
    let home = with_store();
    write_flow(
        &home,
        "g",
        flow(
            "g",
            json!({"lock": "rel", "lock_hold_secs": 600}),
            json!([step("publish", json!({}))]),
        ),
    );
    script(
        &home,
        "publish",
        &format!(
            "echo '{}'\nexit 1\n",
            refusal("NotTty", "not_tty", "publish")
        ),
    );
    let daemon = lock_daemon(&home, false);
    let r = home.run(&["flow", "run", "g"]);
    let env = refused(&r, "NotTty", "flow_waiting_human");
    let run_id = env["data"]["run_id"].as_str().unwrap();
    drop(daemon);

    let before = flow_files(&home, run_id);
    let r = home.run(&["flow", "cancel", run_id]);
    refused(&r, "Busy", "daemon_down");
    assert_eq!(
        flow_files(&home, run_id),
        before,
        "a refused cancel writes nothing"
    );

    fs::remove_file(home.socket()).unwrap();
    let daemon = lock_daemon(&home, false);
    let canceled = home.run(&["flow", "cancel", run_id]).ok();
    assert_eq!(canceled["state"], "canceled");
    let release = daemon.operations().last().unwrap()["params"].clone();
    assert_eq!(release["op"], "release");
    assert_eq!(release["lease_id"], "0123456789abcdef0123456789abcdef");
}

#[test]
fn queue_options_need_a_flow_lock() {
    let home = with_store();
    write_flow(
        &home,
        "free",
        flow("free", json!({}), json!([{"name": "one", "run": "true"}])),
    );
    for args in [vec!["--queue"], vec!["--settle-secs", "5"]] {
        let r = home.run(&[vec!["flow", "run", "free"], args].concat());
        refused(&r, "InvalidInput", "flow_queue_needs_lock");
    }
    assert!(!root(&home).join("handoff").exists());
}

#[test]
fn the_settle_time_passes_once() {
    let home = with_store();
    write_locked_flow(&home, "q", "true");
    let polled = home.path().join("polled");
    // It lives until `flow run` has seen it alive and asks for the lock.
    let mut child = std::process::Command::new("sh")
        .args(["-c", &until_exists(&polled)])
        .spawn()
        .unwrap();
    let daemon = queue_daemon(&home, move |_| {
        fs::write(&polled, "").unwrap();
        its_turn(true)
    });
    let pid = child.id().to_string();
    let args = [
        "flow",
        "run",
        "q",
        "--queue",
        "--wait-pid",
        &pid,
        "--settle-secs",
        "2",
    ];
    // It passes after the process, so the lock itself needs none.
    let run_id = home.run(&args).ok()["run_id"].as_str().unwrap().to_owned();
    child.wait().unwrap();
    assert_eq!(
        run_json(&home, &run_id)["prewait"]["wait_pid"]["settle_secs"],
        2
    );
    // The process is gone from the start: only the lock is left to settle.
    home.run(&args).ok();
    let settle: Vec<Value> = enqueues(&daemon)
        .iter()
        .map(|q| q["params"]["settle_secs"].clone())
        .collect();
    assert_eq!(settle, [0, 2]);
}

#[test]
fn a_queue_poll_is_one_plain_request_with_the_time_the_wait_began() {
    let home = with_store();
    write_locked_flow(&home, "q", "true");
    let daemon = queue_daemon(&home, |n| its_turn(n >= 3));
    let launched = home.run(&["flow", "run", "q", "--detach", "--queue"]).ok();
    let run_id = launched["run_id"].as_str().unwrap();
    let since = run_json(&home, run_id)["queue"]["since_ms"].clone();
    assert!(since.is_u64());
    eventually(15, "the run completes", || {
        run_json(&home, run_id)["state"] == "completed"
    });
    let requests = daemon.requests();
    let is_poll = |q: &Value| q["params"]["op"] == "enqueue";
    let first = requests.iter().position(is_poll).unwrap();
    let last = requests.iter().rposition(is_poll).unwrap();
    assert_eq!(last - first, 3, "nothing goes with a poll: {requests:?}");
    for poll in &requests[first..=last] {
        assert_eq!(poll["params"]["queued_at_ms"], since, "{poll}");
        // Repeating a poll is harmless, so the daemon need not remember it.
        assert_eq!(poll.get("request_id"), None, "{poll}");
    }
}

#[test]
fn a_queued_run_can_be_stopped_while_the_daemon_hangs() {
    struct Resume(Arc<AtomicBool>);
    impl Drop for Resume {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let home = with_store();
    write_locked_flow(&home, "q", "true");
    let hangs = Arc::new(AtomicBool::new(true));
    let hung = hangs.clone();
    let daemon = queue_daemon(&home, move |_| {
        while hung.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        its_turn(false)
    });
    let resume = Resume(hangs);
    let child = spawn(&home, &["flow", "run", "q", "--queue"]);
    eventually(15, "the run polls", || !enqueues(&daemon).is_empty());
    terminate(&child);
    let out = finish(child, 25);
    drop(resume);
    assert_eq!(out.code, 143, "{out:?}");
    let env = refused(&out, "Busy", "flow_parked");
    assert_eq!(env["error"]["detail"]["cause"], "interrupted");
}

#[test]
fn a_resumed_queue_run_waits_its_turn_again() {
    let home = with_store();
    write_locked_flow(&home, "q", "true");
    let daemon = queue_daemon(&home, |_| its_turn(false));
    let child = spawn(&home, &["flow", "run", "q", "--queue"]);
    eventually(15, "the run polls", || !enqueues(&daemon).is_empty());
    terminate(&child);
    let env = refused(&finish(child, 15), "Busy", "flow_parked");
    let run_id = env["data"]["run_id"].as_str().unwrap();
    let since = enqueues(&daemon)[0]["params"]["queued_at_ms"].clone();
    drop(daemon);

    fs::remove_file(home.socket()).unwrap();
    let old = lock_daemon(&home, false);
    let r = finish(spawn(&home, &["flow", "resume", run_id]), 15);
    let env = refused(&r, "Unsupported", "daemon_too_old");
    assert_eq!(env["error"]["detail"]["feature"], "flow.queue");
    assert_eq!(run_json(&home, run_id)["state"], "parked");
    drop(old);

    fs::remove_file(home.socket()).unwrap();
    let daemon = queue_daemon(&home, |_| its_turn(true));
    let data = home.run(&["flow", "resume", run_id]).ok();
    assert_eq!(data["state"], "completed");
    // The time it lay parked does not count.
    let again = enqueues(&daemon)[0]["params"]["queued_at_ms"].clone();
    assert!(again.as_u64() > since.as_u64(), "{again} after {since}");
}

#[test]
fn queued_runs_start_in_launch_order_across_a_daemon_restart() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"a\n")]);
    let order = live.home.path().join("order.log");
    let started = live.home.path().join("started");
    let go = live.home.path().join("go");
    let say = |what: &str| format!("echo {what} >> '{}'", order.display());
    let hold = format!(
        "{}; touch '{}'; {}; {}",
        say("1-start"),
        started.display(),
        until_exists(&go),
        say("1-end")
    );
    write_locked_flow(&live.home, "first", &hold);
    write_locked_flow(&live.home, "second", &say("2"));
    write_locked_flow(&live.home, "third", &say("3"));
    let launch = |name: &str| {
        let data = live.run(&["flow", "run", name, "--detach", "--queue"]).ok();
        data["run_id"].as_str().unwrap().to_owned()
    };
    let runs = live.serve(|_| {
        let first = launch("first");
        eventually(10, "the first step starts", || started.exists());
        let runs = [first, launch("second"), launch("third")];
        eventually(10, "both runs are queued", || {
            let status = live.run(&["flow", "status", "--all"]).ok();
            status["queues"][0]["waiters"]
                .as_array()
                .is_some_and(|w| w.len() == 2)
        });
        runs
    });
    // Long enough for each of them to find no daemon.
    std::thread::sleep(Duration::from_secs(3));
    for run in &runs[1..] {
        assert_eq!(live_run_json(&live, run)["state"], "queued");
    }
    live.serve(|_| {
        fs::write(&go, "").unwrap();
        for run in &runs {
            wait_for_state(&live, run, &["completed"], Duration::from_secs(40));
        }
    });
    let lines = fs::read_to_string(&order).unwrap();
    assert_eq!(
        lines.lines().collect::<Vec<_>>(),
        ["1-start", "1-end", "2", "3"]
    );
}

// Strict publish plans, the same CLI child reviewers use and a private daemon.
fn strict_release(home: &Home) {
    script(
        home,
        "candidate-test",
        r#"set -eu
test ! -e .git
test "$(cat "$1/a.txt")" = base
test "$2" = "$PWD"
test "$TMPDIR" = "$STRATA_FLOW_OUTPUT_DIR"
echo "$PWD" > "$CARGO_TARGET_DIR/tested"
echo "test $(cat a.txt) $STRATA_FLOW_PLAN_ID" >> "$HOME/calls"
if test -f "$HOME/fail-b" && test "$(cat a.txt)" = b; then exit 17; fi
if test -f "$HOME/mutate"; then echo edited > a.txt; fi
"#,
    );
    script(
        home,
        "review-candidate",
        r#"set -eu
test "$(cat "$STRATA_FLOW_OUTPUT_DIR/tested")" = "$PWD"
test "$5" = "$STRATA_FLOW_DIFF"
test -s "$5"
test -s "$6"
echo "review $(cat a.txt) $STRATA_FLOW_PLAN_ID" >> "$HOME/calls"
status=approved
if test -f "$HOME/fix" && test "$3" = 1; then status=changes_requested; fi
"$1" handoff verdict --run "$2" --review "$3:code" --evidence "$4" --status "$status"
if test -f "$HOME/edit-diff"; then echo changed >> "$5"; fi
"#,
    );
    write_flow(
        home,
        "strict",
        flow(
            "strict",
            json!({"repo":"tool", "strict_publish":{"paths":{"tool":["a.txt"]},"tests":["test"]},
               "defaults":{"error_policy":"park"}}),
            json!([
                {"name":"test", "run":"sh {{ home }}/candidate-test.sh {{ repo_main }} {{ repo_dir }}"},
                {"name":"review","review_loop":{"scope":"code","max_rounds":2,
                    "review":{"run":"sh {{ home }}/review-candidate.sh {{ strata_bin }} {{ run_id }} {{ review.round }} {{ review.evidence }} {{ review.diff }} {{ review.request }}"},
                    "fix":{"run":"echo fix >> {{ home }}/calls && echo b > a.txt"}
                }},
                {"name":"publish","gate":"publish"}
            ]),
        ),
    );
}

#[test]
fn strict_publish_check_reports_the_local_diagnostic_on_park_and_abort() {
    for (policy, code, reason) in [
        ("park", "Busy", "flow_parked"),
        ("abort", "CheckFailed", "flow_step_failed"),
    ] {
        let live = support::live::Live::new(
            &["tool"],
            &[("a.txt", b"base\n"), (".gitignore", b"next-env.d.ts\n")],
        );
        let home = &live.home;
        strict_release(home);
        let flow_path = home.config_dir().join("flows/strict.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&flow_path).unwrap()).unwrap();
        doc["defaults"]["error_policy"] = json!(policy);
        write_flow(home, "strict", doc);
        let command = format!("sh {}/typecheck.sh --noEmit", home.canon().display());
        script(
            home,
            "typecheck",
            r#"set -eu
test "$(cat next-env.d.ts)" = generated
echo first-line >&2
printf '%010000d' 1
echo final-diagnostic >&2
exit 23"#,
        );
        let config = home.config_dir().join("config.toml");
        let text = fs::read_to_string(&config).unwrap().replace(
            "[repo.tool]\n",
            &format!("[repo.tool]\nseed_files = [\"next-env.d.ts\"]\nchecks = [{command:?}]\n"),
        );
        fs::write(config, text).unwrap();
        support::live::write(&live.main("tool"), "next-env.d.ts", b"generated\n");
        live.serve(|_| {
            let session = live.new_session("check-diagnostic", "tool");
            support::live::write(&live.ws(&session, "tool"), "a.txt", b"edited\n");
            let run = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
            let result = refused(&run, code, reason);
            let detail = &result["error"]["detail"];
            assert_eq!(detail["step"], "publish");
            assert_eq!(detail["step_reason"], "publish_failed");
            assert_eq!(detail["step_error"]["code"], "CheckFailed");
            assert_eq!(detail["command"], command);
            assert_eq!(detail["exit_code"], 23);
            let tail = detail["output_tail"].as_str().unwrap();
            assert!(tail.len() <= strata_publish::CHECK_OUTPUT_TAIL);
            assert!(tail.ends_with("final-diagnostic\n") && !tail.contains("first-line"));
            let id = result["data"]["run_id"].as_str().unwrap();
            let status = live.run(&["flow", "status", id]).ok();
            let step = &status["runs"][0]["steps"][2];
            assert_eq!(step["exit"], 23);
            assert_eq!(step["error"]["detail"]["command"], command);
            assert_eq!(step["error"]["detail"]["output_tail"], tail);
            let dir = Path::new(result["data"]["handoff_dir"].as_str().unwrap());
            let file: Value =
                serde_json::from_slice(&fs::read(dir.join("flow/run.json")).unwrap()).unwrap();
            let summary = file["transitions"].as_array().unwrap().last().unwrap()["summary"]
                .as_str()
                .unwrap();
            assert!(!summary.contains("final-diagnostic") && !summary.contains("typecheck.sh"));
            if policy == "park" {
                let aborted = live.run(&["flow", "resume", id, "--abort"]);
                let reply = refused(&aborted, "CheckFailed", "flow_failed");
                let detail = &reply["error"]["detail"];
                assert_eq!(detail["cause"], "aborted");
                for key in [
                    "exit",
                    "exit_code",
                    "signal",
                    "step_error",
                    "step_reason",
                    "command",
                    "output_tail",
                ] {
                    assert!(detail[key].is_null(), "stale {key} on abort: {detail}");
                }
                // The earlier attempt is still available through flow status.
                let status = live.run(&["flow", "status", id]).ok();
                assert_eq!(status["runs"][0]["steps"][2]["exit"], 23);
            }
        });
    }
}

#[test]
fn strict_publish_uses_rendered_overrides_then_the_latest_manual_subject_per_repo() {
    for (shared, per_repo) in [(true, true), (false, true), (false, false)] {
        let live = support::live::Live::new(&["tool", "lib"], &[("a.txt", b"base\n")]);
        strict_release(&live.home);
        let path = live.home.config_dir().join("flows/strict.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["strict_publish"]["paths"]["lib"] = json!(["a.txt"]);
        if shared {
            // Confirmation applies to the later push only. This flow should
            // reach the local chain without any interactive resume.
            let config = live.home.config_dir().join("config.toml");
            let text = fs::read_to_string(&config)
                .unwrap()
                .replace("confirm = false", "confirm = true");
            fs::write(config, text).unwrap();
            doc["vars"] = json!({"change":"overridden"});
            doc["strict_publish"]["message"] = json!("fix: {{ change }}\n\nFor {{ ticket }}");
        }
        if per_repo {
            doc["strict_publish"]["message_for"] = json!({"lib":"fix({{ repo }}): {{ change }}"});
        }
        write_flow(&live.home, "strict", doc);
        live.serve(|_| {
            let session = live.new_session("message-test", "tool,lib");
            let tool = live.ws(&session, "tool");
            support::live::write(&tool, "a.txt", b"first\n");
            live.run_in(
                &tool,
                &["checkpoint", "-m", "first subject", "--path", "a.txt"],
            )
            .ok();
            support::live::write(&tool, "a.txt", b"second\n");
            live.run_in(
                &tool,
                &[
                    "checkpoint",
                    "-m",
                    "latest subject\n\nprivate notes",
                    "--path",
                    "a.txt",
                ],
            )
            .ok();
            if !shared {
                // Consume the ordinary publish message window. The strict
                // fallback still needs the subject for this session and repo.
                support::live::write(&tool, "other.txt", b"separate change\n");
                live.run(&["publish", "--from", &format!("{session}:tool:other.txt")])
                    .ok();
            }
            support::live::write(&live.ws(&session, "lib"), "a.txt", b"second\n");
            let result = live.run(&[
                "flow",
                "run",
                "strict",
                "--session",
                session.as_str(),
                "--var",
                "change=don't expand {{ ticket }}",
            ]);
            let data = result.ok();
            let id = data["plan_id"].as_str().unwrap();
            let plan = live.run(&["publish", "status", id]).ok();
            assert_eq!(plan["repos"].as_array().unwrap().len(), 2);
            for row in plan["repos"].as_array().unwrap() {
                let repo = row["repo"].as_str().unwrap();
                let commit = row["execution"]["commit"].as_str().unwrap();
                let text = support::git(
                    &live.main(repo),
                    live.home.path(),
                    &["log", "-1", "--format=%B", commit],
                );
                let want = match (shared, per_repo, repo) {
                    (_, true, "lib") => "fix(lib): don't expand {{ ticket }}",
                    (true, _, "tool") => "fix: don't expand {{ ticket }}\n\nFor message-test",
                    (false, _, "tool") => "latest subject",
                    (_, false, "lib") => {
                        assert!(row["message"]["text"].is_null());
                        assert!(
                            text.starts_with("strata publish ") && text.contains(" (lib)\n"),
                            "{text}"
                        );
                        continue;
                    }
                    _ => panic!("unexpected repo {repo}"),
                };
                assert_eq!(row["message"]["text"], want);
                assert!(text.starts_with(&format!("{want}\n\nsessions: ")), "{text}");
            }
        });
    }
}

#[test]
fn strict_message_validation_runs_after_interpolation_before_checkpointing() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    let path = live.home.config_dir().join("flows/strict.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["strict_publish"]["message"] = json!("{{ change }}");
    doc["defaults"]["error_policy"] = json!("abort");
    write_flow(&live.home, "strict", doc);
    live.serve(|core| {
        let session = live.new_session("reserved-message", "tool");
        support::live::write(&live.ws(&session, "tool"), "a.txt", b"updated\n");
        let out = live.run(&[
            "flow",
            "run",
            "strict",
            "--session",
            session.as_str(),
            "--var",
            "change=fix subject\n\nStrata-Publish: injected",
        ]);
        let reply = refused(&out, "InvalidInput", "flow_step_failed");
        assert_eq!(
            reply["error"]["detail"]["step_reason"],
            "plan_prepare_failed"
        );
        assert!(!out.stdout.contains("injected"));
        assert!(core.store.publishes().unwrap().is_empty());
        assert!(!live.requests.lock().unwrap().iter().any(|m| matches!(
            m.as_str(),
            "checkpoint" | "publish_prepare" | "publish_execute"
        )));
    });
}

#[test]
fn detached_strict_flow_reaches_the_background_worker_but_ordinary_runs_do_not() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    write_flow(
        &live.home,
        "ordinary",
        flow("ordinary", json!({}), json!([{"name":"test","run":"true"}])),
    );
    live.serve_with_background(|core| {
        eventually(10, "observer started", || core.memory_running_for_test());
        let session = live.new_session("private-detached", "tool");
        support::live::write(&live.ws(&session, "tool"), "a.txt", b"private-source\n");
        let run = |name: &str, flags: &[&str]| {
            let mut args = vec!["flow", "run", name, "--session", session.as_str()];
            args.extend_from_slice(flags);
            live.run(&args).ok()
        };
        assert_eq!(run("ordinary", &[])["state"], "completed");
        assert_eq!(run("strict", &["--dry-run"])["dry_run"], true);
        assert!(!live.root.join("memory").exists());
        assert_eq!(core.memory_queue_for_test(), 0);

        let launched = run("strict", &["--detach"]);
        assert_eq!(launched["detached"], true);
        let id = launched["run_id"].as_str().unwrap();
        wait_for_state(&live, id, &["completed"], Duration::from_secs(30));
        let memory = live.root.join("memory/v1");
        eventually(
            30,
            "one committed edition and no outstanding locator",
            || {
                fs::read_dir(memory.join("repos")).is_ok_and(|mut repos| {
                    repos.any(|entry| entry.unwrap().path().join("CURRENT").is_file())
                }) && fs::read_dir(memory.join("pending"))
                    .is_ok_and(|mut entries| entries.next().is_none())
            },
        );
        let result = live.run(&[
            "memory",
            "query",
            "--session",
            session.as_str(),
            "--",
            "committed",
        ]);
        let hits = &result.ok()["repos"][0]["hits"];
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["outcome"], "committed");
        assert!(!result.stdout.contains("private-") && !result.stdout.contains(id));
        let log = fs::read_to_string(launched["log"].as_str().unwrap()).unwrap();
        assert!(!log.contains("memory_run") && !log.contains("memory/v1"));
        assert_eq!(core.store.publishes().unwrap().len(), 1);
    });
}

#[test]
fn strict_flow_completes_against_an_old_prepare_parser_even_after_a_peer_change() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    for replaced in [false, true] {
        let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
        live.serve_scripted(vec![], |core, prompts| {
            let _worker = Worker::attach(core).unwrap();
            let session = live.new_session("legacy-flow", "tool");
            support::live::write(&live.ws(&session, "tool"), "a.txt", b"change\n");
            let client = Home::new();
            for file in ["config.toml", "pins.json"] {
                fs::copy(
                    live.home.config_dir().join(file),
                    client.config_dir().join(file),
                )
                .unwrap();
            }
            strict_release(&client);
            // The proxy changes only capability discovery and the legacy
            // parser. The daemon still prepares, verifies and delivers.
            let socket = live.home.socket();
            let peer = FakeDaemon::start(&client.socket(), move |q| {
                if q["method"] == "publish_prepare" && q["params"].get("memory_run").is_some() {
                    return json!({"id":q["id"], "ok":false, "error":{
                        "rpc":"Failed","message":"publish_prepare: unknown field `memory_run`"
                    }});
                }
                let mut stream = UnixStream::connect(&socket).unwrap();
                writeln!(stream, "{q}").unwrap();
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line).unwrap();
                let mut reply: Value = serde_json::from_str(&line).unwrap();
                if !replaced && q["method"] == "daemon_status" {
                    reply["data"]["features"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|f| f != "memory.strict.v1");
                }
                reply
            });
            let result = client.run(&["flow", "run", "strict", "--session", session.as_str()]);
            assert_eq!(result.ok()["state"], "completed");
            assert!(!result.stderr.contains("memory_run"));
            let requests = peer.operations();
            let prepares = requests
                .iter()
                .filter(|q| q["method"] == "publish_prepare")
                .count();
            assert_eq!(prepares, 1 + usize::from(replaced));
            let dispatched = live.requests.lock().unwrap();
            for method in ["checkpoint", "publish_prepare", "publish_execute"] {
                assert_eq!(dispatched.iter().filter(|m| *m == method).count(), 1);
            }
            assert_eq!(core.store.publishes().unwrap().len(), 1);
            assert!(prompts.shown().is_empty());
            assert_eq!(core.memory_queue_for_test(), 0);
            assert!(!live.root.join("memory").exists());
        });
    }
}

#[test]
fn a_strict_flow_that_fails_after_publish_does_not_record_delivery() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    let path = live.home.config_dir().join("flows/strict.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["steps"].as_array_mut().unwrap().push(json!({
        "name":"tail", "run":"exit 9", "error_policy":"abort"
    }));
    fs::write(path, doc.to_string()).unwrap();
    live.serve_scripted(vec![], |core, prompts| {
        let mut worker = Worker::attach(core).unwrap();
        let session = live.new_session("private-tail", "tool");
        support::live::write(&live.ws(&session, "tool"), "a.txt", b"private-change\n");
        let result = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
        let data = &result.env()["data"];
        assert_eq!(data["state"], "failed");
        assert_eq!(data["step"], "tail");
        let plan = data["plan_id"].as_str().unwrap();
        assert_eq!(live.run(&["publish", "status", plan]).ok()["state"], "done");
        assert_eq!(core.memory_queue_for_test(), 1);
        worker.pass(SystemTime::now(), Instant::now(), &|| false, |_| Ok(()));
        assert!(!live.root.join("memory/v1/repos").exists());
        assert_eq!(
            fs::read_dir(live.root.join("memory/v1/pending"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(core.store.publishes().unwrap().len(), 1);
        assert!(prompts.shown().is_empty());
    });
}

#[test]
fn strict_flow_retests_b_and_commits_the_tree_of_the_second_request() {
    use support::live::{Live, write};
    let live = Live::new(
        &["tool"],
        &[("a.txt", b"base\n"), ("other", b"unchanged\n")],
    );
    let home = live.home.path();
    strict_release(&live.home);
    fs::write(home.join("fix"), "").unwrap();
    fs::write(home.join("fail-b"), "").unwrap();
    live.serve(|core| {
        let mut worker = Worker::attach(core).unwrap();
        let session = live.new_session("B3", "tool");
        let ws = live.ws(&session, "tool");
        write(&ws, "a.txt", b"a\n");
        write(&ws, "other", b"not selected\n");
        let start = ["flow", "run", "strict", "--session", session.as_str()];
        let dry = live.run(&[&start[..], &["--dry-run"]].concat()).ok();
        assert_eq!(dry["resolved"]["strict_publish"]["tests"], json!(["test"]));
        let skipped = live.run(&[&start[..], &["--skip","test"]].concat());
        assert_eq!(skipped.reason(), "flow_invalid", "{skipped:?}");
        assert!(!live.root.join("handoff").exists());
        let stopped = live.run(&start);
        let env = refused(&stopped, "Busy", "flow_parked");
        let id = env["data"]["run_id"].as_str().unwrap();
        let run = live_run_json(&live, id);
        assert_eq!(run["steps"][0]["exit"], 17, "{stopped:?}\n{run:#}");
        assert_eq!(run["cursor"]["review_round"], 2);
        assert!(run["verdict"].is_null());
        assert!(run["steps"][0]["evidence"].is_null());
        assert!(core.store.publishes().unwrap().is_empty());
        let run_dir = live.root.join("handoff").join(id);
        let read = |p:&str| serde_json::from_slice::<Value>(&fs::read(run_dir.join(p)).unwrap()).unwrap();
        let a = read("reviews/r1-code/request.json");
        let first = a["version"]["plan_id"].as_str().unwrap();
        let second = run["evidence"]["version"]["plan_id"].as_str().unwrap();
        let observed = live.run(&["flow","status",id]).ok();
        assert_eq!(observed["runs"][0]["evidence"], run["evidence"]);
        assert_eq!(observed["runs"][0]["step"]["review_round"], 2);
        assert_ne!(first, second);
        assert_eq!(core.memory_queue_for_test(), 2);
        let now = Instant::now();
        worker.pass(SystemTime::now(), now, &|| false, |_| Ok(()));
        assert!(!live.root.join("memory/v1/repos").exists());
        assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "b\n");
        assert!(!run_dir.join("reviews/r2-code/verdict.json").exists());
        let skip = live.run(&["flow","resume",id,"--skip","test"]);
        assert_eq!(skip.reason(), "flow_resume_step");
        assert!(core.store.publishes().unwrap().is_empty());
        fs::remove_file(home.join("fail-b")).unwrap();
        let finish = live.run(&["flow","resume",id,"--rerun","test"]);
        assert_eq!(finish.ok()["state"], "completed", "{finish:?}");
        assert_eq!(finish.ok()["plan_id"], second);
        let b = read("reviews/r2-code/request.json");
        assert_eq!(b["schema_version"], 2);
        assert_eq!(b["version"], run["evidence"]["version"]);
        assert_eq!(b["version"], read("reviews/r2-code/verdict.json")["version"]);
        let dir = Path::new(b["target"]["repos"]["tool"]["workspace"].as_str().unwrap());
        assert!(dir.starts_with(&run_dir));
        assert_eq!(fs::read_to_string(dir.join("other")).unwrap(), "unchanged\n");
        assert_eq!(fs::read_to_string(home.join("calls")).unwrap(),
            format!("test a {first}\nreview a {first}\nfix\ntest b {second}\ntest b {second}\nreview b {second}\n"));
        let status = live.run(&["publish","status",second]).ok();
        assert_eq!(status["state"], "done");
        let commit = status["repos"][0]["execution"]["commit"].as_str().unwrap();
        let tree = support::git(&live.main("tool"), home, &["rev-parse", &format!("{commit}^{{tree}}")]);
        assert_eq!(b["version"]["repos"]["tool"]["tree"], tree);
        worker.pass(SystemTime::now(), now + Duration::from_secs(2), &|| false, |_| Ok(()));
        let rows = live.run(&["memory","status","--session",session.as_str()]).ok();
        assert_eq!(rows["repos"][0]["entries"], 1);
        assert_eq!(fs::read_dir(live.root.join("memory/v1/pending")).unwrap().count(), 0);
        assert_eq!(core.store.publishes().unwrap().len(), 1);
    });
}

#[test]
fn strict_candidate_drift_keeps_the_original_exit_paths_plan_and_guidance() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    script(
        &live.home,
        "candidate-test",
        r#"
echo "$STRATA_FLOW_PLAN_ID" > "$HOME/dirty-plan"
echo generated > tsconfig.tsbuildinfo
exit 2
"#,
    );
    live.serve(|core| {
        let session = live.new_session("B3-typecheck", "tool");
        support::live::write(&live.ws(&session, "tool"), "a.txt", b"edited\n");
        let r = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
        let env = refused(&r, "Busy", "flow_parked");
        let detail = &env["error"]["detail"];
        let dirty = fs::read_to_string(live.home.path().join("dirty-plan")).unwrap();
        assert_eq!(detail["step_reason"], "candidate_changed", "{env:#}");
        assert_eq!(detail["exit_code"], 2);
        assert_eq!(
            detail["changed_paths"],
            json!(["src/tool/tsconfig.tsbuildinfo"])
        );
        assert_eq!(detail["changed_path_count"], 1);
        assert_eq!(detail["plan_id"], dirty.trim());
        assert_ne!(env["data"]["plan_id"], dirty.trim());
        let message = env["error"]["message"].as_str().unwrap();
        for text in ["tsconfig.tsbuildinfo", "exit 2", "$STRATA_FLOW_OUTPUT_DIR"] {
            assert!(message.contains(text), "{message}");
        }
        let run = live_run_json(&live, env["data"]["run_id"].as_str().unwrap());
        assert_eq!(run["steps"][0]["exit"], 2);
        assert!(run["steps"][0]["evidence"].is_null());
        assert!(core.store.publishes().unwrap().is_empty());
    });
}

#[test]
fn strict_flow_rebuilds_mutated_inputs_away_from_the_source_session() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    let marker = live.home.path().join("mutate");
    fs::write(&marker, "").unwrap();
    live.serve(|core| {
        let session = live.new_session("B3-mutate", "tool");
        let ws = live.ws(&session, "tool");
        support::live::write(&ws, "a.txt", b"a\n");
        let r = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
        let env = refused(&r, "Busy", "flow_parked");
        let id = env["data"]["run_id"].as_str().unwrap();
        let run = live_run_json(&live, id);
        assert_eq!(run["steps"][0]["reason"], "candidate_changed", "{run:#}");
        assert!(run["steps"][0]["evidence"].is_null());
        assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "a\n");
        assert!(core.store.publishes().unwrap().is_empty());
        let new_id = run["evidence"]["version"]["plan_id"].as_str().unwrap();
        let src = live
            .root
            .join("handoff")
            .join(id)
            .join("flow")
            .join(new_id)
            .join("inputs/src/tool/a.txt");
        assert_eq!(fs::read_to_string(src).unwrap(), "a\n");
        fs::remove_file(&marker).unwrap();
        assert_eq!(live.run(&["flow", "resume", id]).ok()["state"], "completed");
        assert_eq!(core.store.publishes().unwrap().len(), 1);
    });
}

#[test]
fn strict_flow_requires_the_plan_capability_before_allocating_or_checkpointing() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    let session = live.serve(|_| live.new_session("B3-old", "tool"));
    fs::remove_file(live.home.socket()).unwrap();
    let daemon = FakeDaemon::start(&live.home.socket(), |q| {
        assert_eq!(q["method"], "daemon_status");
        json!({"id":q["id"],"ok":true,"data":{"features":["flow.lock"]}})
    });
    let r = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
    let env = refused(&r, "Unsupported", "daemon_too_old");
    assert_eq!(env["error"]["detail"]["feature"], "publish.strict_plan");
    assert!(daemon.operations().is_empty());
    assert!(!live.root.join("handoff").exists());
}

#[test]
fn guarded_strict_flow_has_the_same_prompt_and_delivery_even_if_observation_stalls_or_fails() {
    use strata_daemon::memory::vault::Step;
    use strata_daemon::seams::Verdict;

    let mut baseline = None;
    for mode in ["absent", "healthy", "stalled", "failed"] {
        let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
        live.write_config_guarded(&["tool"]);
        strict_release(&live.home);
        live.serve_scripted(vec![Verdict::pass()], |core, prompts| {
            let mut observer = (mode != "absent").then(|| Worker::attach(core).unwrap());
            let session = live.new_session("private-gate", "tool");
            support::live::write(&live.ws(&session, "tool"), "a.txt", b"private-edit\n");
            let start = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
            let waiting = refused(&start, "NotTty", "flow_waiting_human");
            let run = waiting["data"]["run_id"].as_str().unwrap();
            let plan = waiting["data"]["plan_id"].as_str().unwrap();
            assert!(prompts.shown().is_empty());
            assert!(core.store.publishes().unwrap().is_empty());
            assert_eq!(
                core.memory_queue_for_test(),
                usize::from(observer.is_some())
            );
            assert!(!live.root.join("memory").exists());
            let resume =
                || live.run_tty_env(&live.sb, &["flow", "run", "strict", "--resume", run], &[]);
            let mut resumed = None;
            let now = Instant::now();
            if let Some(worker) = &mut observer {
                worker.pass(SystemTime::now(), now, &|| false, |event| {
                    if mode == "stalled" && matches!(event, Event::Staged) {
                        // Hold the worker mid-write until the terminal resume
                        // returns. No worker progress is possible in between.
                        resumed = Some(resume());
                    }
                    Ok(())
                });
                if mode != "stalled" {
                    assert!(prompts.shown().is_empty());
                    assert!(!live.root.join("memory/v1/repos").exists());
                } else {
                    assert!(resumed.is_some());
                }
            }
            let done = resumed.unwrap_or_else(resume);
            assert_eq!(done.ok()["state"], "completed", "{mode}");
            assert_eq!(done.ok()["plan_id"], plan);
            assert!(
                done.stderr
                    .contains("publish --plan will ask to confirm: push tool to origin/main")
            );
            assert!(!start.stderr.contains("memory") && !done.stderr.contains("memory"));
            let shown = prompts.shown();
            let probes = prompts.probes();
            assert_eq!(shown.len(), 1);
            assert!(shown[0].starts_with("push tool to origin/main at "));
            let calls = live.requests.lock().unwrap().clone();
            for method in ["checkpoint", "publish_prepare", "publish_execute"] {
                assert_eq!(calls.iter().filter(|m| *m == method).count(), 1);
            }
            // Compare the envelopes across cases, excluding only per-run IDs
            // and paths. No prompt, status field or extra RPC belongs to memory.
            let mut envelopes = json!([waiting, done.env()]);
            for envelope in envelopes.as_array_mut().unwrap() {
                for event in envelope["data"]["events"].as_array_mut().unwrap() {
                    assert!(event["event_id"].take().is_string());
                }
                assert!(envelope["data"]["handoff_dir"].take().is_string());
            }
            let normalized = envelopes
                .to_string()
                .replace(run, "RUN")
                .replace(plan, "PLAN");
            let result = (
                normalized,
                calls,
                probes,
                shown[0].replace(live.sb.to_str().unwrap(), "FIXTURE"),
            );
            assert_eq!(
                &result,
                baseline.get_or_insert_with(|| result.clone()),
                "{mode}"
            );
            let status = || live.run(&["publish", "status", plan]).ok();
            let before = status();
            let execution = &before["repos"][0]["execution"];
            assert_eq!(execution["attempts"], 1);
            assert_eq!(execution["state"], "pushed");
            let origin = || {
                support::git(
                    &live.sb.join("tool-origin.git"),
                    live.home.path(),
                    &["rev-parse", "main"],
                )
            };
            assert_eq!(execution["commit"], origin());
            if let Some(worker) = &mut observer {
                let mut failed = false;
                worker.pass(
                    SystemTime::now(),
                    now + Duration::from_secs(2),
                    &|| false,
                    |event| {
                        if mode == "failed" && matches!(event, Event::Write(_, Step::InstallRepo)) {
                            failed = true;
                            return Err(std::io::ErrorKind::StorageFull.into());
                        }
                        Ok(())
                    },
                );
                assert_eq!(failed, mode == "failed");
                if failed {
                    assert_eq!(
                        live.run(&["memory", "status", "--session", session.as_str()])
                            .ok()["repos"][0]["entries"],
                        0
                    );
                }
                worker.pass(
                    SystemTime::now(),
                    now + Duration::from_secs(10),
                    &|| false,
                    |_| Ok(()),
                );
                let query = live
                    .run(&[
                        "memory",
                        "query",
                        "--session",
                        session.as_str(),
                        "--",
                        "pushed",
                    ])
                    .ok();
                let hits = query["repos"][0]["hits"].as_array().unwrap();
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0]["outcome"], "pushed");
                assert!(!query.to_string().contains("private-"));
            } else {
                assert!(!live.root.join("memory").exists());
            }
            assert_eq!(prompts.shown(), shown);
            assert_eq!(prompts.probes(), probes);
            assert_eq!(status(), before);
            assert_eq!(execution["commit"], origin());
            assert_eq!(core.store.publishes().unwrap().len(), 1);
        });
    }
}

#[test]
fn strict_flow_terminal_resume_revalidates_before_asking_for_confirmation() {
    use strata_daemon::seams::Verdict;
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    live.write_config_guarded(&["tool"]);
    strict_release(&live.home);
    live.serve_scripted(vec![Verdict::pass()], |core, prompts| {
        let session = live.new_session("B3-confirm", "tool");
        let ws = live.ws(&session, "tool");
        support::live::write(&ws, "a.txt", b"a\n");
        let start = ["flow", "run", "strict", "--session", session.as_str()];
        let stopped = live.run(&start);
        let env = refused(&stopped, "NotTty", "flow_waiting_human");
        let id = env["data"]["run_id"].as_str().unwrap();
        assert_eq!(
            env["error"]["detail"]["command"],
            format!("git-strata flow resume {id}")
        );
        let resume = ["flow", "resume", id];
        assert_eq!(live.run(&resume).reason(), "flow_waiting_human");
        let verdict = live
            .root
            .join("handoff")
            .join(id)
            .join("reviews/r1-code/verdict.json");
        let original = fs::read(&verdict).unwrap();
        let mut bad: Value = serde_json::from_slice(&original).unwrap();
        bad["scope"] = json!("other");
        fs::write(&verdict, bad.to_string()).unwrap();
        let tampered = live.run_tty_env(&live.sb, &resume, &[]);
        assert_ne!(tampered.code, 0);
        assert!(prompts.shown().is_empty());
        assert!(core.store.publishes().unwrap().is_empty());
        fs::write(&verdict, original).unwrap();
        let again = live.run(&resume);
        assert_eq!(again.reason(), "flow_waiting_human", "{again:?}");
        let done = live.run_tty_env(&live.sb, &resume, &[]);
        assert_eq!(done.ok()["state"], "completed", "{done:?}");
        assert_eq!(prompts.shown().len(), 1);
        assert_eq!(core.store.publishes().unwrap().len(), 1);
    });
}

#[test]
fn strict_flow_withdraws_an_approval_if_the_reviewer_changed_the_diff() {
    let live = support::live::Live::new(&["tool"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    fs::write(live.home.path().join("edit-diff"), "").unwrap();
    live.serve(|core| {
        let session = live.new_session("B3-diff", "tool");
        support::live::write(&live.ws(&session, "tool"), "a.txt", b"a\n");
        let run = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
        let env = refused(&run, "Busy", "flow_parked");
        let dir = Path::new(env["data"]["handoff_dir"].as_str().unwrap());
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        let state = live_run_json(&live, env["data"]["run_id"].as_str().unwrap());
        assert_eq!(state["steps"][1]["reason"], "candidate_changed");
        assert_eq!(env["error"]["detail"]["step"], "review");
        assert_eq!(
            env["error"]["detail"]["changed_paths"],
            json!(["diff.json"])
        );
        assert_eq!(env["error"]["detail"]["exit_code"], 0);
        assert_eq!(state["cursor"]["name"], "test");
        assert_eq!(manifest["reviews"][0]["status"], "pending");
        assert!(!dir.join("reviews/r1-code/verdict.json").exists());
        assert!(!dir.join("reviews/r1-code/request.json").exists());
        assert!(core.store.publishes().unwrap().is_empty());
    });
}

#[test]
fn strict_flow_exports_every_selected_repo_and_the_full_diff_beyond_the_status_limit() {
    let live = support::live::Live::new(&["tool", "lib"], &[("a.txt", b"base\n")]);
    strict_release(&live.home);
    let path = live.home.config_dir().join("flows/strict.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["strict_publish"]["paths"] = json!({"tool":["src"],"lib":["a.txt"]});
    doc["steps"][0]["run"] = json!(
        "test -s src/200.txt && test \"$(cat ../lib/a.txt)\" = dependency && sh {{ home }}/candidate-test.sh {{ repo_main }} {{ repo_dir }}"
    );
    fs::write(path, doc.to_string()).unwrap();
    live.serve(|core| {
        let mut worker = Worker::attach(core).unwrap();
        let session = live.new_session("B3-two", "tool,lib");
        let ws = live.ws(&session, "tool");
        for i in 0..201 {
            support::live::write(&ws, &format!("src/{i:03}.txt"), b"new\n");
        }
        support::live::write(&live.ws(&session, "lib"), "a.txt", b"dependency\n");
        let result = live.run(&["flow", "run", "strict", "--session", session.as_str()]);
        let data = result.ok();
        let id = data["plan_id"].as_str().unwrap();
        let run_dir = Path::new(data["handoff_dir"].as_str().unwrap());
        let read = |file: &Path| serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap();
        let request = read(&run_dir.join("reviews/r1-code/request.json"));
        let diff = read(Path::new(request["target"]["diff_hint"].as_str().unwrap()));
        assert_eq!(diff["plan_id"], id);
        assert_eq!(diff["repos"], request["version"]["repos"]);
        assert_eq!(diff["changes"]["lib"].as_array().unwrap().len(), 1);
        assert_eq!(diff["changes"]["tool"].as_array().unwrap().len(), 201);
        let plan = live.run(&["publish", "status", id]).ok();
        assert_eq!(plan["repos"].as_array().unwrap().len(), 2);
        for row in plan["repos"].as_array().unwrap() {
            let name = row["repo"].as_str().unwrap();
            assert_eq!(diff["repos"][name]["tree"], row["tree"]);
            if name == "tool" {
                assert_eq!(row["diff"].as_array().unwrap().len(), 200);
            }
        }
        assert_eq!(core.store.publishes().unwrap().len(), 2);
        assert_eq!(core.memory_queue_for_test(), 1);
        let sessions = live.root.join("sessions");
        let workspaces = support::tree::Tree::of(&sessions);
        let handoff = support::tree::Tree::of(run_dir);
        let syncs = core.store.sync_counts();
        worker.pass(SystemTime::now(), Instant::now(), &|| false, |_| Ok(()));
        workspaces.assert_same(&sessions);
        handoff.assert_same(run_dir);
        assert_eq!(core.store.sync_counts(), syncs);
        let paths = live
            .run(&["memory", "path", "--session", session.as_str()])
            .ok();
        let query = live
            .run(&[
                "memory",
                "query",
                "--session",
                session.as_str(),
                "--",
                "committed",
            ])
            .ok();
        let rows = query["repos"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for (index, (name, count)) in [("lib", 1), ("tool", 201)].into_iter().enumerate() {
            assert_eq!(rows[index]["repo"], name);
            let hits = rows[index]["hits"].as_array().unwrap();
            assert_eq!(hits.len(), 1);
            let bundle = Path::new(paths["repos"][index]["path"].as_str().unwrap());
            let note = fs::read_to_string(bundle.join(hits[0]["path"].as_str().unwrap())).unwrap();
            assert!(note.contains(&format!("x-strata-changed-paths: {count}\n")));
            for private in [
                id,
                data["run_id"].as_str().unwrap(),
                session.as_str(),
                "a.txt",
                "200.txt",
                "dependency",
                "B3-two",
            ] {
                assert!(!note.contains(private));
            }
        }
        assert_ne!(rows[0]["hits"][0]["id"], rows[1]["hits"][0]["id"]);
    });
}
