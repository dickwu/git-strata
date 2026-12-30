//! `publish --prepare`, `publish --plan` and `publish status` end to end
//! (cli.md, "Publish plans").

mod support;

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use strata_client::Kind;
use strata_daemon::seams::Verdict;
use strata_publish::seams::{self, FailPoint};
use strata_types::RepoName;
use support::doctor::advance_main;
use support::live::{Live, write};
use support::{FakeDaemon, Home, Run};

/// The data of a success that had nothing to say to a human.
fn quiet(run: &Run) -> Value {
    assert!(run.stderr.is_empty(), "{run:?}");
    run.ok()
}

/// What reached the daemon since `start`, without the probes.
fn asked(live: &Live, start: usize) -> Vec<String> {
    let seen = live.requests.lock().unwrap();
    let asked = seen[start..].iter().filter(|m| *m != "daemon_status");
    asked.cloned().collect()
}

/// A session with one edit in `repo`, the `--from` that names it, and a plan.
fn planned(live: &Live, repo: &str) -> (std::path::PathBuf, String, Value) {
    let session = live.new_session("T-plan", repo);
    let ws = live.ws(&session, repo);
    write(&ws, "a.txt", b"two\n");
    let from = format!("{session}:a.txt");
    let ask = ["publish", "--prepare", "--from", &from, "-m", "ship it"];
    let plan = quiet(&live.run(&ask));
    (ws, from, plan)
}

fn id(plan: &Value) -> &str {
    plan["plan_id"].as_str().unwrap_or_else(|| panic!("{plan}"))
}

/// What `args` tells a human whose stderr is a terminal.
fn told(live: &Live, args: &[&str]) -> String {
    let (master, slave) = support::pty();
    let mut c = live.home.cmd(args);
    c.stdout(Stdio::null()).stderr(Stdio::from(slave));
    let mut child = c.spawn().expect("spawn git-strata");
    // It holds a copy of the terminal, and the read ends with the last one.
    drop(c);
    let mut said = Vec::new();
    // A terminal may end with an error; what was read before it is in `said`.
    let _ = fs::File::from(master).read_to_end(&mut said);
    let said = String::from_utf8(said).unwrap().replace("\r\n", "\n");
    assert!(child.wait().unwrap().success(), "{args:?}: {said}");
    said
}

#[test]
fn a_plan_is_prepared_shown_and_published() {
    let live = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    live.serve(|core| {
        let _observer = strata_daemon::memory::worker::Worker::attach(core).unwrap();
        let start = live.requests.lock().unwrap().len();
        let (_, _, plan) = planned(&live, "tool");
        assert!(plan.get("group_validation").is_none());
        assert_eq!(
            asked(&live, start),
            ["new", "checkpoint", "publish_prepare"]
        );
        assert_eq!(plan["state"], "not_started");
        assert_eq!(plan["validity"], json!({ "ok": true, "problems": [] }));
        let repo = &plan["repos"][0];
        assert_eq!(repo["diff"][0]["path"], "a.txt");
        assert_eq!(
            repo["message"],
            json!({ "text": "ship it", "source": "flag" })
        );
        assert!(core.store.publishes().unwrap().is_empty());

        assert_eq!(
            quiet(&live.run(&["publish", "status", id(&plan)])),
            plan,
            "status repeats what prepare said"
        );

        let run = ["publish", "--plan", id(&plan)];
        let done = quiet(&live.run(&run));
        assert_eq!(done["plan_id"], plan["plan_id"]);
        assert_eq!(done["state"], "done");
        let commit = done["commits"]["tool"].as_str().unwrap();
        let main = live.main("tool");
        let tree = support::git(
            &main,
            live.home.path(),
            &["rev-parse", &format!("{commit}^{{tree}}")],
        );
        assert_eq!(
            repo["tree"],
            json!(tree),
            "the reviewed tree is what landed"
        );

        // Again: reported, and nothing is done a second time.
        let again = quiet(&live.run(&run));
        assert_eq!(again["commits"], json!({}));
        assert_eq!(again["already_published"][0]["commit"], json!(commit));
        assert_eq!(core.store.publishes().unwrap().len(), 1);
        let now = quiet(&live.run(&["publish", "status", id(&plan)]));
        let execution = &now["repos"][0]["execution"];
        assert_eq!(execution["state"], "committed");
        assert_eq!(execution["commit"], json!(commit));
        assert_eq!(execution["attempts"], 1, "the second call was no run");
        let steps = json!({
            "commit": "done", "ref": "done", "push": "not_requested",
            "rebase": "done", "auto_close": "not_requested",
        });
        assert_eq!(execution["steps"], steps);
        assert_eq!(core.memory_queue_for_test(), 0);
        assert!(!live.root.join("memory").exists());
    });
}

/// The words of a command line, as a shell reads them.
fn words(line: &str) -> Vec<String> {
    let print = format!("printf '%s\\n' {line}");
    let out = Command::new("/bin/sh").args(["-c", &print]).output();
    let out = String::from_utf8(out.unwrap().stdout).unwrap();
    out.lines().map(str::to_owned).collect()
}

#[test]
fn an_edit_after_the_review_needs_a_new_plan() {
    let live = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    live.serve(|core| {
        let (ws, _, plan) = planned(&live, "tool");
        write(&ws, "a.txt", b"three\n");
        let refused = live.run(&["publish", "--plan", id(&plan)]);
        assert_eq!(refused.err_code(), "Drift", "{refused:?}");
        assert_eq!(refused.reason(), "plan_expired");
        let detail = refused.env()["error"]["detail"].clone();
        assert_eq!(detail["why"], "source_changed", "{detail}");
        assert_eq!(detail["paths"], json!(["a.txt"]), "{detail}");
        assert_eq!(detail["plan"], plan["plan_id"]);
        assert!(core.store.publishes().unwrap().is_empty());

        // The refused plan is still shown, and says why it cannot run.
        let shown = quiet(&live.run(&["publish", "status", id(&plan)]));
        assert_eq!(shown["validity"]["ok"], false);
        let why = &shown["validity"]["problems"][0]["detail"]["why"];
        assert_eq!(why, "source_changed");

        // `fix` is a command line that asks for the same again.
        let fix = words(detail["fix"].as_str().unwrap());
        let fix: Vec<&str> = fix.iter().map(String::as_str).collect();
        assert_eq!(fix[..4], ["git-strata", "publish", "--prepare", "--from"]);
        let next = quiet(&live.run(&fix[1..]));
        assert_ne!(next["plan_id"], plan["plan_id"]);
        assert_eq!(next["repos"][0]["message"]["text"], "ship it");
        quiet(&live.run(&["publish", "--plan", id(&next)]));
    });
}

/// What a run had done before it stopped is in `data`, as for `publish`, with
/// the plan and how far it is.
#[test]
fn a_run_that_stops_half_way_says_how_far_it_got() {
    let live = Live::new(&["front", "tool"], &[("a.txt", b"one\n")]);
    let config = live.home.config_dir().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let table = "[repo.tool]\n";
    assert_eq!(text.matches(table).count(), 1, "{text}");
    let failing = text.replace(table, "[repo.tool]\nchecks = [\"false\"]\n");
    fs::write(&config, failing).unwrap();
    live.serve(|_| {
        let [front, tool] = ["front", "tool"].map(|repo| {
            let session = live.new_session("T-half", repo);
            write(&live.ws(&session, repo), "a.txt", b"two\n");
            format!("{session}:{repo}:a.txt")
        });
        let ask = ["publish", "--prepare", "--from", &front, "--from", &tool];
        let plan = quiet(&live.run(&ask));

        let stopped = live.run(&["publish", "--plan", id(&plan)]);
        assert_eq!(stopped.err_code(), "CheckFailed", "{stopped:?}");
        let data = stopped.env()["data"].clone();
        assert_eq!(data["plan_id"], plan["plan_id"], "{data}");
        assert_eq!(data["state"], "partial");
        assert!(data["commits"]["front"].is_string(), "{data}");
        assert!(data["commits"]["tool"].is_null(), "{data}");
        let now = quiet(&live.run(&["publish", "status", id(&plan)]));
        assert_eq!(now["state"], "partial");
    });
}

/// `app` pushes and asks a human each time.
fn guarded() -> Live {
    let live = Live::new(&["app"], &[("a.txt", b"one\n")]);
    live.write_config_guarded(&["app"]);
    live
}

/// `app` pushes, and nobody is asked.
fn unguarded() -> Live {
    let live = guarded();
    let config = live.home.config_dir().join("config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    for key in ["deploy_on_push", "confirm"] {
        let on = format!("{key} = true");
        assert_eq!(text.matches(&on).count(), 1, "{text}");
        text = text.replace(&on, &format!("{key} = false"));
    }
    fs::write(&config, text).unwrap();
    live
}

fn origin(live: &Live) -> String {
    let dir = live.sb.join("app-origin.git");
    support::git(&dir, live.home.path(), &["rev-parse", "main"])
}

#[test]
fn a_plan_id_does_not_stand_for_the_human() {
    let live = guarded();
    let verdicts = vec![Verdict::la(-2), Verdict::pass()];
    live.serve_scripted(verdicts, |core, prompts| {
        let before = origin(&live);
        // Preparing asks nobody: it neither commits nor pushes.
        let (_, _, plan) = planned(&live, "app");
        assert_eq!(plan["repos"][0]["confirm"], true);
        let run = ["publish", "--plan", id(&plan)];

        // No terminal: the plan is read and nothing is sent.
        let start = live.requests.lock().unwrap().len();
        let refused = live.run(&run);
        assert_eq!(refused.err_code(), "NotTty", "{refused:?}");
        let command = &refused.env()["error"]["detail"]["command"];
        assert_eq!(command, &json!(format!("publish --plan {}", id(&plan))));
        assert_eq!(asked(&live, start), ["publish_status"]);
        assert!(prompts.shown().is_empty());

        // A terminal and a human who says no.
        let refused = live.run_tty_env(&live.sb, &run, &[]);
        assert_eq!(refused.err_code(), "NotConfirmed", "{refused:?}");
        assert_eq!(prompts.shown().len(), 1);
        assert!(core.store.publishes().unwrap().is_empty());
        assert_eq!(origin(&live), before);

        // The earlier no used nothing up, and the yes is asked for again.
        let done = live.run_tty_env(&live.sb, &run, &[]);
        assert_eq!(done.ok()["state"], "done");
        assert_eq!(prompts.shown().len(), 2);
        assert_eq!(done.ok()["commits"]["app"], json!(origin(&live)));
        for said in [
            "app (not_started): 1 changed paths for main, on ",
            "\n  commit: ship it\n",
            "\n  M a.txt\n",
            "\n  whole change: git -C ",
            "publish --plan will ask to confirm: push app to origin/main\n",
        ] {
            assert!(done.stderr.contains(said), "{said}: {}", done.stderr);
        }

        // With nothing left to push there is nobody to ask.
        let again = quiet(&live.run(&run));
        assert_eq!(again["already_published"][0]["repo"], "app");
        assert_eq!(prompts.shown().len(), 2);
        let shown = told(&live, &["publish", "status", id(&plan)]);
        let steps = "commit done, ref done, push done, rebase done, auto_close not_requested";
        for said in ["app (pushed): ", &format!("\n  steps: {steps}\n")] {
            assert!(shown.contains(said), "{said}: {shown}");
        }
    });
}

/// The daemon goes on after a run of it died, and the next call finds the
/// commit. It is not at origin, so that is no success.
#[test]
fn a_commit_whose_push_was_never_sent_is_no_success() {
    let live = unguarded();
    live.serve(|core| {
        let (_, from, plan) = planned(&live, "app");
        let before = origin(&live);
        let app = RepoName::try_from("app".to_owned()).unwrap();
        seams::crash_once(&core.gits[&app], FailPoint::BeforePush);
        let run = ["publish", "--plan", id(&plan)];
        assert_eq!(live.run(&run).err_code(), "Unknown");

        let again = live.run(&run);
        assert_eq!(again.err_code(), "PushRefused", "{again:?}");
        assert_eq!(again.reason(), "push_not_sent");
        let reply = again.env();
        let (detail, data) = (&reply["error"]["detail"], &reply["data"]);
        assert_eq!(detail["repo"], "app");
        assert_eq!(detail["commit"], data["already_published"][0]["commit"]);
        assert_eq!(data["state"], "partial");
        assert_eq!(origin(&live), before);

        // There is nothing left to plan either, and the answer is the same.
        let prepare = ["publish", "--prepare", "--from", &from];
        let nothing = live.run(&prepare);
        assert_eq!(nothing.err_code(), "PushRefused", "{nothing:?}");
        assert_eq!(nothing.reason(), "push_not_sent");
        let nothing = nothing.env();
        assert_eq!(nothing["error"]["detail"], *detail);
        assert_eq!(nothing["data"]["plan_id"], Value::Null);
        assert_eq!(nothing["data"]["landed"][0]["commit"], detail["commit"]);

        // `fix` is what is left to do.
        let fix = words(detail["fix"].as_str().unwrap());
        assert_eq!(fix, ["git-strata", "push", "app"]);
        live.run(&["push", "app"]).ok();
        assert_eq!(json!(origin(&live)), detail["commit"]);
        let done = quiet(&live.run(&run));
        assert_eq!(done["state"], "done");
        assert_eq!(done["already_published"][0]["push"]["kind"], "Pushed");
        let landed = &quiet(&live.run(&prepare))["landed"][0];
        assert_eq!(landed["push"]["kind"], "Pushed", "{landed:#}");
    });
}

/// Nobody answered the push, origin went on without the commit, and a human took
/// it off the chain. There is nothing to push any more, and `fix` plans the
/// change again.
#[test]
fn a_dropped_commit_is_planned_again_and_not_pushed() {
    let live = unguarded();
    let on_push = |body: &str| {
        let hook = live.sb.join("app-origin.git/hooks/pre-receive");
        fs::write(&hook, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    };
    live.serve(|core| {
        let (_, _, plan) = planned(&live, "app");
        let run = ["publish", "--plan", id(&plan)];
        let git = &core.gits[&RepoName::try_from("app".to_owned()).unwrap()];
        let started = Instant::now();
        on_push("sleep 2\nexit 1");
        seams::set_push_timeout(git, Some(Duration::from_millis(300)));
        let lost = live.run(&run);
        assert_eq!(lost.err_code(), "Unknown", "{lost:?}");
        assert_eq!(lost.reason(), "push_unknown");
        seams::set_push_timeout(git, None);
        std::thread::sleep(Duration::from_secs(3).saturating_sub(started.elapsed()));
        on_push("exit 0");
        advance_main(&live, core, "app", "b.txt", b"theirs\n");
        let drop = json!({ "repo": "app", "choice": "AcceptOriginDrop" });
        strata_client::call(&live.home.socket(), "chain_resolve", drop, Kind::Write).unwrap();

        let refused = live.run(&run);
        assert_eq!(refused.err_code(), "PushRefused", "{refused:?}");
        assert_eq!(refused.reason(), "commit_dropped");
        let reply = refused.env();
        let (detail, data) = (&reply["error"]["detail"], &reply["data"]);
        assert_eq!(detail["repo"], "app");
        assert_eq!(detail["commit"], data["already_published"][0]["commit"]);
        let fix = words(detail["fix"].as_str().unwrap());
        let fix: Vec<&str> = fix.iter().map(String::as_str).collect();
        assert_eq!(fix[..3], ["git-strata", "publish", "--prepare"]);
        let next = quiet(&live.run(&fix[1..]));
        assert_eq!(next["repos"][0]["message"]["text"], "ship it");
        let done = quiet(&live.run(&["publish", "--plan", id(&next)]));
        assert_eq!(done["commits"]["app"], json!(origin(&live)));
    });
}

#[test]
fn nobody_is_sent_to_a_terminal_for_a_plan_that_cannot_run() {
    let live = guarded();
    live.serve_scripted(vec![], |_, prompts| {
        let (ws, _, plan) = planned(&live, "app");
        write(&ws, "a.txt", b"three\n");
        let start = live.requests.lock().unwrap().len();
        let refused = live.run(&["publish", "--plan", id(&plan)]);
        assert_eq!(refused.err_code(), "Drift", "{refused:?}");
        assert_eq!(refused.reason(), "plan_expired");
        assert_eq!(asked(&live, start), ["publish_status"]);
        assert!(prompts.shown().is_empty());
    });
}

/// A daemon from before the plans must not be left with half a request.
#[test]
fn an_old_daemon_is_refused_before_the_first_checkpoint() {
    let live = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let from = live.serve(|_| {
        let session = live.new_session("T-old", "tool");
        write(&live.ws(&session, "tool"), "a.txt", b"two\n");
        format!("{session}:a.txt")
    });
    fs::remove_file(live.home.socket()).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let old = FakeDaemon::start(&live.home.socket(), move |q| {
        assert_eq!(q["method"], "daemon_status", "{q}");
        let data = json!({ "version": version, "features": ["publish.message", "snapshot"] });
        json!({ "id": q["id"], "ok": true, "data": data })
    });
    for args in [
        &["publish", "--prepare", "--from", &from][..],
        &["publish", "--plan", "plan-abcdefgh"],
        &["publish", "status", "plan-abcdefgh"],
    ] {
        let run = live.run(args);
        assert_eq!(run.err_code(), "Unsupported", "{run:?}");
        assert_eq!(run.reason(), "daemon_too_old", "{run:?}");
        let feature = &run.env()["error"]["detail"]["feature"];
        assert_eq!(feature, "publish.strict_plan");
    }
    assert_eq!(old.requests().len(), 3);
}

#[test]
fn group_validation_checks_the_combination_and_keeps_its_report() {
    let live = Live::new(&["shared", "web"], &[("a.txt", b"one\n")]);
    let path = live.home.config_dir().join("config.toml");
    let config = fs::read_to_string(&path).unwrap().replace(
        "[repo.web]\n",
        "[repo.web]\ncheck_siblings = [\"shared\"]\nchecks = [\"grep -q new ../shared/a.txt\"]\ngroup_checks = [\"grep -q client a.txt\", \"test ! -e debug\"]\n",
    );
    fs::write(&path, config).unwrap();
    live.serve(|core| {
        let a = live.new_session("T-api", "shared");
        let b = live.new_session("T-web", "web");
        write(&live.ws(&a, "shared"), "a.txt", b"new interface\n");
        write(&live.ws(&b, "web"), "a.txt", b"client\n");
        write(&live.ws(&b, "web"), "debug", b"private\n");
        let plan = quiet(&live.run(&[
            "publish",
            "--prepare",
            "--validate-group",
            "--from",
            &format!("{a}:shared:a.txt"),
            "--from",
            &format!("{b}:web:a.txt"),
        ]));
        let group = &plan["group_validation"];
        assert_eq!(group["rollout_order"], "unverified", "{plan}");
        assert_eq!(group["repos"][0]["status"], "not_configured");
        assert_eq!(group["repos"][1]["status"], "passed");
        assert_eq!(group["repos"][1]["checks_ran"], 1);
        assert_eq!(group["repos"][1]["group_checks_ran"], 2);
        assert!(core.store.publishes().unwrap().is_empty());
        let show = ["publish", "status", id(&plan)];
        assert_eq!(quiet(&live.run(&show)), plan);
        let text = told(&live, &show);
        assert!(
            text.contains("web (candidate)") && text.contains("unverified"),
            "{text}"
        );
        let out = quiet(&live.run(&["publish", "--plan", id(&plan)]));
        assert_eq!(out["state"], "done");
        assert_eq!(out["checks_ran"], 1, "mandatory publish check still runs");
    });
}

#[test]
fn group_validation_needs_its_own_feature_before_checkpointing() {
    let live = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let from = live.serve(|_| {
        let s = live.new_session("T-old", "tool");
        format!("{s}:a.txt")
    });
    fs::remove_file(live.home.socket()).unwrap();
    let old = FakeDaemon::start(&live.home.socket(), |q| {
        let data = match q["method"].as_str().unwrap() {
            "daemon_status" => {
                json!({"version": env!("CARGO_PKG_VERSION"), "features": ["publish.strict_plan"]})
            }
            "checkpoint" => json!({"checkpoint":{"id":1}}),
            "publish_prepare" => {
                assert!(q["params"].get("validate_group").is_none(), "{q}");
                json!({"plan_id":"plan-abcdefgh"})
            }
            _ => panic!("unexpected request {q}"),
        };
        json!({"id": q["id"], "ok": true, "data": data})
    });
    let run = live.run(&["publish", "--prepare", "--validate-group", "--from", &from]);
    assert_eq!(run.err_code(), "Unsupported", "{run:?}");
    assert_eq!(run.reason(), "daemon_too_old");
    assert_eq!(
        run.env()["error"]["detail"]["feature"],
        "publish.validate_group"
    );
    assert_eq!(old.requests().len(), 1);
    let plain = quiet(&live.run(&["publish", "--prepare", "--from", &from]));
    assert_eq!(plain["plan_id"], "plan-abcdefgh");
}

#[test]
fn group_validation_requires_the_report_even_if_the_peer_advertises_support() {
    let live = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let from = live.serve(|_| format!("{}:a.txt", live.new_session("T-report", "tool")));
    fs::remove_file(live.home.socket()).unwrap();
    let peer = FakeDaemon::start(&live.home.socket(), |q| {
        let data = match q["method"].as_str().unwrap() {
            "daemon_status" => json!({
                "version":env!("CARGO_PKG_VERSION"),
                "features":["publish.strict_plan","publish.validate_group","memory.strict.v1"]
            }),
            "checkpoint" => json!({"checkpoint":{"id":1}}),
            "publish_prepare" => {
                assert_eq!(q["params"]["validate_group"], true);
                assert!(q["params"].get("memory_run").is_none());
                json!({"plan_id":"plan-abcdefgh"})
            }
            _ => panic!("unexpected request {q}"),
        };
        json!({"id": q["id"], "ok": true, "data": data})
    });
    let run = live.run(&["publish", "--prepare", "--validate-group", "--from", &from]);
    assert_eq!(run.reason(), "rpc_failed", "{run:?}");
    let sent = peer
        .requests()
        .into_iter()
        .filter(|q| q["method"] == "publish_prepare")
        .count();
    assert_eq!(sent, 1);
}

#[test]
fn a_daemon_change_after_checkpoint_cannot_drop_group_validation() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let live = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let from = live.serve(|_| format!("{}:a.txt", live.new_session("T-swap", "tool")));
    fs::remove_file(live.home.socket()).unwrap();
    let checkpointed = AtomicBool::new(false);
    let peer = FakeDaemon::start(&live.home.socket(), move |q| {
        let data = match q["method"].as_str().unwrap() {
            "daemon_status" => {
                let mut features = vec!["publish.strict_plan"];
                if !checkpointed.load(Ordering::SeqCst) {
                    features.push("publish.validate_group");
                }
                json!({"version":env!("CARGO_PKG_VERSION"), "features":features})
            }
            "checkpoint" => {
                assert!(!checkpointed.swap(true, Ordering::SeqCst));
                json!({"checkpoint":{"id":1}})
            }
            _ => panic!("the older daemon must never receive a prepare: {q}"),
        };
        json!({"id": q["id"], "ok": true, "data": data})
    });
    let run = live.run(&["publish", "--prepare", "--validate-group", "--from", &from]);
    assert_eq!(run.reason(), "daemon_too_old", "{run:?}");
    assert_eq!(
        run.env()["error"]["detail"]["feature"],
        "publish.validate_group"
    );
    assert!(peer.requests().iter().any(|q| q["method"] == "checkpoint"));
}

#[test]
fn what_the_flags_refuse_is_said_without_the_daemon() {
    let home = Home::new();
    let daemon = FakeDaemon::start(&home.socket(), |q| panic!("a bad call was sent: {q}"));
    let from = "s-abcdefgh:a.txt";
    for args in [
        &["publish", "--plan", "plan-abcdefgh", "--from", from][..],
        &["publish", "--plan", "plan-abcdefgh", "-m", "text"],
        &["publish", "--plan", "plan-abcdefgh", "--dry-run"],
        &["publish", "--plan", "plan-abcdefgh", "--prepare"],
        &["publish", "--prepare", "--dry-run", "--from", from],
        &["publish", "--validate-group", "--from", from],
        &["publish", "--validate-group", "--dry-run", "--from", from],
        &["publish", "--validate-group", "--plan", "plan-abcdefgh"],
        &[
            "publish",
            "--validate-group",
            "--assign",
            "a.txt",
            "s-abcdefgh",
        ],
        &["publish", "--prepare", "--assign", "a.txt", "s-abcdefgh"],
        &["publish", "--from", from, "status", "plan-abcdefgh"],
        &["publish", "status"],
    ] {
        let run = home.run(args);
        assert_eq!(run.err_code(), "InvalidInput", "{run:?}");
        assert_eq!(run.reason(), "args", "{run:?}");
    }
    for args in [&["publish", "--plan", "7"], &["publish", "status", "7"]] {
        let run = home.run(args);
        assert_eq!(run.err_code(), "InvalidInput", "{run:?}");
        assert_eq!(run.reason(), "plan_id", "{run:?}");
    }
    let run = home.run(&["publish", "stauts", "plan-abcdefgh"]);
    assert_eq!(run.reason(), "unknown_command", "{run:?}");
    let detail = &run.env()["error"]["detail"];
    assert_eq!(detail["group"], "publish");
    assert_eq!(detail["commands"], json!(["status"]));
    assert_eq!(daemon.connections(), 0);
}
