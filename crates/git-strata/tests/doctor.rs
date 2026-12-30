//! `git-strata doctor` end to end: what it promises, and what it says about
//! the daemon. Two things hold throughout: doctor changes nothing, and what
//! it could not look at is never a pass. `doctor_work.rs` has the store, the
//! repos and the sessions.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_store::{PublishPhase, Store};
use support::doctor::*;
use support::live::{Live, write};
use support::tree::Tree;
use support::{FakeDaemon, Home, Run};

#[test]
fn with_nothing_installed_it_reports_and_creates_nothing() {
    let home = Home::new();
    let before = Tree::of(home.path());
    let d = home.run(&["doctor", "--json"]).ok();
    before.assert_same(home.path());

    assert_eq!(d["healthy"], false);
    assert_check(&d, "config/readable", "fail", "no_config");
    assert_blocked(&d, "memory/root", "config/readable");
    assert_check(&d, "daemon/running", "fail", "daemon_down");
    assert_eq!(check(&d, "daemon/running")["next"]["by"], "human");
    for c in ["version", "capabilities", "accepting", "config", "warnings"] {
        assert_blocked(&d, &format!("daemon/{c}"), "daemon/running");
    }
    for c in [
        "open",
        "sessions",
        "publishes",
        "proposals",
        "integrity",
        "leftovers",
    ] {
        assert_blocked(&d, &format!("store/{c}"), "config/readable");
    }
    let timing = json!({ "available": false, "blocked_by": "daemon/running" });
    assert_eq!(d["timing"], timing);
    let summary = json!({ "pass": 0, "warn": 0, "fail": 2, "unchecked": 12 });
    assert_eq!(d["summary"], summary);

    // What was asked for is still named when it cannot be looked at.
    let args = ["doctor", "--session", "T-1", "--repo", "tool", "--json"];
    let d = home.run(&args).ok();
    assert_blocked(&d, "session:T-1/state", "config/readable");
    assert_blocked(&d, "repo:tool/checkout", "config/readable");
}

/// With the launchd `Sockets` entry a connect starts the daemon, so a
/// socket that somebody listens on is no reason to connect.
#[test]
fn it_connects_only_while_a_daemon_holds_the_lock() {
    let home = Home::new();
    let daemon = fake(&home, json!({}));
    let d = home.run(&["doctor", "--json"]).ok();
    assert_check(&d, "daemon/running", "fail", "daemon_down");
    assert_eq!(daemon.connections(), 0, "launchd would have started one");
    assert!(!strata_daemon::lock_path(&home.config_dir()).exists());

    let held = hold_lock(&home);
    let d = home.run(&["doctor", "--json"]).ok();
    assert_check(&d, "daemon/running", "pass", "ok");
    let asked = daemon.requests();
    assert_eq!(asked.len(), 2, "one status, one with the timing: {asked:?}");
    assert!(asked.iter().all(|q| q["method"] == "daemon_status"));

    // A lock file nobody holds is what a stopped daemon leaves.
    drop(held);
    await_unlocked(&home);
    let d = home.run(&["doctor", "--json"]).ok();
    assert_check(&d, "daemon/running", "fail", "daemon_down");
    assert_eq!(daemon.requests().len(), 2);
}

#[test]
fn an_older_daemon_is_never_sent_what_it_does_not_know() {
    let home = Home::new();
    let _held = hold_lock(&home);
    let schema = strata_types::STORE_SCHEMA - 1;
    let extra = json!({ "features": ["sync"], "version": "0.3.3", "store_schema": schema });
    let old = fake(&home, extra);
    let d = home.run(&["doctor", "--json"]).ok();
    assert_check(&d, "daemon/version", "warn", "daemon_older");
    assert_check(&d, "daemon/capabilities", "warn", "store_schema_older");
    let timing = json!({ "available": false, "blocked_by": "daemon/capabilities" });
    assert_eq!(d["timing"], timing);
    for q in old.requests() {
        assert!(q["params"].get("stages").is_none(), "{q}");
    }
    drop(old);

    // Below the oldest release this CLI may talk to.
    let _older = fake(&home, json!({ "version": "0.2.0" }));
    let d = home.run(&["doctor", "--json"]).ok();
    assert_check(&d, "daemon/running", "pass", "ok");
    assert_check(&d, "daemon/version", "fail", "daemon_too_old");
    assert_blocked(&d, "daemon/capabilities", "daemon/version");
}

/// A later daemon refuses every request of a CLI it does not serve any more,
/// `daemon status` too: only an update helps.
#[test]
fn a_daemon_that_refuses_this_cli_is_running() {
    let home = Home::new();
    let _held = hold_lock(&home);
    let detail = json!({ "reason": "client_too_old", "min_client": "99.0.0" });
    let _newer = refusing(&home, "InvalidInput", detail);
    let d = home.run(&["doctor", "--json"]).ok();
    assert_check(&d, "daemon/running", "pass", "ok");
    assert_check(&d, "daemon/version", "fail", "client_too_old");
    assert_no_command(&d, "daemon/version");
    let evidence = &check(&d, "daemon/version")["evidence"];
    assert_eq!(evidence["min_client"], "99.0.0");
    assert_blocked(&d, "daemon/capabilities", "daemon/version");
}

#[test]
fn a_silent_daemon_is_unchecked_and_does_not_hold_doctor_up() {
    let home = Home::new();
    let _held = hold_lock(&home);
    let _silent = FakeDaemon::start(&home.socket(), |q| {
        std::thread::sleep(Duration::from_secs(4));
        json!({ "id": q["id"], "ok": true, "data": {} })
    });
    // macOS checks a new executable the first time it runs.
    home.run(&["--version"]);
    let started = Instant::now();
    let d = home.run(&["doctor", "--timeout", "3", "--json"]).ok();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}: {d:#}");
    assert_check(&d, "daemon/running", "unchecked", "timeout");
    let ms = check(&d, "daemon/running")["timeout_ms"].as_u64().unwrap();
    assert!((900..=1100).contains(&ms), "a third of the budget: {ms}");
    assert_blocked(&d, "daemon/version", "daemon/running");
    assert_eq!(d["healthy"], false);
}

/// A daemon that starts, migrates the store or waits for the store's volume
/// holds its lock and refuses. Restarting it would cut off what it does.
#[test]
fn a_daemon_that_is_not_ready_is_left_to_it() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|_| lv.new_session("T-1", "tool"));
    let _held = hold_lock(&lv.home);
    let look = |reason: &'static str, status: &str| {
        let _busy = refusing(&lv.home, "Busy", json!({ "reason": reason }));
        let d = lv.run(&["doctor", "--json"]).ok();
        assert_check(&d, "daemon/running", status, reason);
        assert_blocked(&d, "daemon/version", "daemon/running");
        let checks = d["checks"].as_array().unwrap();
        let runs = checks.iter().filter_map(|c| c["next"]["run"].as_str());
        for run in runs {
            let restarts = ["daemon stop", "daemon start"].map(|c| run.contains(c));
            assert_eq!(restarts, [false; 2], "{reason}: {run}");
        }
        d
    };
    let d = look("upgrading", "warn");
    assert_check(&d, "store/open", "pass", "ok");
    assert_check(&d, "repo:tool/chain", "pass", "nothing_published");
    assert_blocked(&d, "store/integrity", "daemon/running");

    // About to migrate the store, which a reader that stays would stop.
    put_old_store(&lv.root);
    let d = look("starting", "warn");
    assert_check(&d, "store/open", "warn", "store_not_migrated");
    let own = |id: &str| check(&d, id)["next"].clone();
    assert_eq!(own("store/open"), own("daemon/running"));
    assert_blocked(&d, "store/integrity", "daemon/running");

    fs::rename(&lv.root, lv.sb.join("unmounted")).unwrap();
    let d = look("store_unavailable", "fail");
    assert_check(&d, "store/open", "fail", "store_missing");
    assert_no_command(&d, "store/open");
    assert_no_command(&d, "daemon/running");
}

#[test]
fn a_draining_daemon_and_its_warnings_are_findings() {
    let home = Home::new();
    let _held = hold_lock(&home);
    let draining = fake(
        &home,
        json!({
            "draining": { "sealed": false, "then": "restart", "expires_at": null },
            "warnings": [{ "VerifyFailed": { "message": "secret" } }, { "UnknownPublish": { "id": 3 } }],
            "config": { "hash": "0", "loaded_at": null, "restart_required": ["paths.root"] },
        }),
    );
    let d = home.run(&["doctor"]).ok();
    assert_check(&d, "daemon/accepting", "warn", "draining");
    assert_check(&d, "daemon/warnings", "fail", "daemon_warns");
    // The check of the publish says more about it.
    let warnings = &check(&d, "daemon/warnings")["evidence"]["warnings"];
    assert_eq!(*warnings, json!([{ "kind": "VerifyFailed" }]));
    assert_check(&d, "daemon/config", "warn", "restart_required");
    let fields = &check(&d, "daemon/config")["evidence"]["fields"];
    assert_eq!(*fields, json!(["paths.root"]));
    drop(draining);

    // Sealed for the app's update or move: only a human ends that.
    let _sealed = fake(&home, json!({ "draining": { "sealed": true } }));
    let d = home.run(&["doctor"]).ok();
    assert_check(&d, "daemon/accepting", "warn", "sealed");
    assert_eq!(check(&d, "daemon/accepting")["next"]["by"], "human");
}

/// Work the store calls open may have begun after the daemon was asked.
#[test]
fn work_is_interrupted_only_when_a_second_look_says_so_too() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let id = lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        let ws = lv.ws(&s, "tool");
        write(&ws, "a.txt", b"two\n");
        lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();
        open_publish(core, &s)
    });
    let publish = format!("publish:{id}/finished");
    let _held = hold_lock(&lv.home);
    // The third answer, after the status and the timing.
    let look = |third: Option<Value>| {
        let answer = move |n| {
            if n < 2 {
                Some(json!({}))
            } else {
                third.clone()
            }
        };
        let daemon = fake_in_turn(&lv.home, answer);
        let d = lv.run(&["doctor", "--json"]).ok();
        assert_eq!(daemon.requests().len(), 3, "it asked once more");
        d
    };
    let row = json!({ "kind": "publish", "session": null, "repo": "tool" });
    // The request of a publish to several repos may name another one, and the
    // run of a plan names none.
    let request = json!({ "method": "publish", "session": null, "repo": "web" });
    let run = json!({ "method": "publish_execute", "session": null, "repo": null });
    for work in [
        json!({ "activity": [row] }),
        json!({ "inflight": [request] }),
        json!({ "inflight": [run] }),
    ] {
        assert_check(&look(Some(work)), &publish, "pass", "running");
    }

    let d = look(Some(json!({})));
    assert_check(&d, &publish, "fail", "publish_interrupted");
    assert_step(&d, &publish, "human", RESTART);

    // It stopped answering, so nobody can say.
    let d = look(None);
    assert_check(&d, "daemon/running", "fail", "not_answering");
    assert_blocked(&d, &publish, "daemon/running");
    assert_status(&d, "daemon/version", "pass");

    // The publish ended while the daemon was asked.
    let store = Store::open(&lv.root, &[]).unwrap();
    let _daemon = fake_in_turn(&lv.home, move |n| {
        if n == 2 {
            let (from, to) = (PublishPhase::Running, PublishPhase::Done);
            let set = store.set_publish_phase(id, from, to, None, SystemTime::now());
            assert!(set.unwrap());
        }
        Some(json!({}))
    });
    let d = lv.run(&["doctor", "--json"]).ok();
    assert_status(&d, &publish, "pass");
}

/// Two checks ask again at once. That one of them gets an answer does not
/// make up for the other, which is blocked by the daemon's silence.
#[test]
fn a_daemon_that_hung_up_once_is_not_answering() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let publishes = lv.serve(|core| {
        ["T-1", "T-2"].map(|ticket| {
            let s = lv.new_session(ticket, "tool");
            let ws = lv.ws(&s, "tool");
            write(&ws, "a.txt", b"two\n");
            lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();
            format!("publish:{}/finished", open_publish(core, &s))
        })
    });
    let _held = hold_lock(&lv.home);
    // After the status and the timing: the first to ask again waits, so that
    // the other asks too, and gets nothing. The other is answered later.
    let daemon = fake_in_turn(&lv.home, |n| {
        let wait = [0, 0, 500, 200].get(n).copied().unwrap_or(0);
        std::thread::sleep(Duration::from_millis(wait));
        (n != 2).then(|| json!({}))
    });
    let d = lv.run(&["doctor", "--json"]).ok();
    assert_eq!(daemon.requests().len(), 4, "both asked again");
    assert_check(&d, "daemon/running", "fail", "not_answering");
    let of = |id: &String| check(&d, id)["reason"].as_str().unwrap().to_string();
    let mut found = publishes.each_ref().map(of);
    found.sort();
    assert_eq!(found, ["blocked", "publish_interrupted"]);
}

#[test]
fn a_broken_config_says_where_and_does_not_leak_what_it_quotes() {
    let home = Home::new();
    let file = home.config_dir().join("config.toml");
    let text = "[webhook.x]\nurl = \"https://hooks.example.com/T0B0/very-secret\" oops\n";
    fs::write(&file, text).unwrap();
    let r = home.run(&["doctor", "--json"]);
    let d = r.ok();
    assert_status(&d, "config/readable", "fail");
    assert_no_command(&d, "config/readable");
    assert!(!format!("{r:?}").contains("secret"), "{r:?}");
    let me = home.path().to_str().unwrap();
    assert!(
        !r.stdout.contains(me),
        "the home directory is `~`: {}",
        r.stdout
    );
    let evidence = &check(&d, "config/readable")["evidence"];
    assert!(evidence["path"].as_str().unwrap().starts_with("~/"));
    let position = "TOML parse error at line 2, column 52";
    assert_eq!(evidence["position"], position, "{evidence:#}");

    // A value it does not allow, by rule, repo and field.
    fs::write(&file, "[paths]\nroot = \"strata\"\n\n[repo]\n").unwrap();
    let d = home.run(&["doctor"]).ok();
    let evidence = &check(&d, "config/readable")["evidence"];
    let named = (&evidence["rule"], &evidence["field"]);
    assert_eq!(named, (&json!("V2"), &json!("root")), "{evidence:#}");

    // Nothing is wrong with the file: the user may not read it.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let d = home.run(&["doctor"]).ok();
    assert_check(&d, "config/readable", "fail", "unreadable");
    let note = &check(&d, "config/readable")["next"]["note"];
    assert!(note.as_str().unwrap().contains("access"), "{note}");
}

#[test]
fn a_healthy_install_passes_every_check_and_is_only_read() {
    let lv = Live::with_deps(&["tool", "web"], &[("a.txt", b"one\n")], &["tool"]);
    // The memory the store's readers share.
    let shared = lv.root.join("store/store.db-tshm");
    let s = lv.serve(|_| {
        let s = lv.new_session("T-1", "tool,web");
        write(&lv.ws(&s, "web"), "b.txt", b"two\n");
        let ws = lv.ws(&s, "web");
        lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();

        let before = Tree::of(&lv.sb);
        let seen = lv.requests.lock().unwrap().len();
        let d = lv.run(&["doctor", "--json"]).ok();
        before.assert_same_but(&lv.sb, &shared);
        let asked = lv.requests.lock().unwrap()[seen..].to_vec();
        assert_eq!(asked, ["daemon_status", "daemon_status"]);
        assert_eq!(d["healthy"], true, "{d:#}");
        assert_eq!(d["summary"]["pass"], d["checks"].as_array().unwrap().len());
        let loaded = &check(&d, "daemon/config")["evidence"]["loaded_at"];
        assert!(
            loaded.as_str().is_some_and(|t| t.ends_with('Z')),
            "{loaded}"
        );
        for id in [
            "config/readable",
            "daemon/config",
            "store/integrity",
            "repo:web/chain",
        ] {
            assert_status(&d, id, "pass");
        }
        assert_status(&d, &format!("session:{s}/state"), "pass");
        assert_status(&d, &format!("workspace:{s}/tool/deps"), "pass");
        assert_status(&d, &format!("workspace:{s}/web/sync"), "pass");
        let totals = &d["timing"]["totals"];
        for stage in ["scan", "clone", "hash", "store_tx", "git_op", "lock_wait"] {
            let count = totals[stage]["count"].as_u64();
            assert!(count > Some(0), "{stage}: {totals:#}");
        }

        // The default reply is short when there is nothing to say.
        let r = lv.run(&["doctor"]);
        let d = r.ok();
        assert_eq!((&d["checks"], &d["omitted"]), (&json!([]), &json!(0)));
        assert_eq!(d["healthy"], true);
        assert!(d["timing"].get("totals").is_none());
        assert!(d["timing"]["slowest"].as_array().unwrap().len() <= 3);
        assert!(r.stdout.len() < 1024, "{}", r.stdout);
        assert_eq!(r.stderr, "", "no terminal, no summary");
        s
    });

    // The same store without a daemon: read, and nothing left behind.
    await_unlocked(&lv.home);
    let before = Tree::of(lv.home.path());
    let d = lv.run(&["doctor", "--json"]).ok();
    before.assert_same_but(lv.home.path(), &shared);
    assert_check(&d, "daemon/running", "fail", "daemon_down");
    assert_status(&d, &format!("workspace:{s}/web/files"), "pass");
}

/// One checkout hangs. Everything else is looked at, and what the probe had
/// found by then stays.
#[test]
fn a_probe_out_of_time_stops_only_what_builds_on_it() {
    let lv = Live::new(&["tool", "web"], &[("a.txt", b"one\n")]);
    lv.serve(|_| {
        let s = lv.new_session("T-1", "tool,web");
        // This git does not return where `tool` is asked for main, until
        // doctor is gone.
        let hangs = "#!/bin/sh\nPATH=\"${PATH#*:}\"\ncase \"$(pwd -P) $*\" in\n\
            */tool/.git\\ *refs/strata/remotes/*) while kill -0 $PPID 2>/dev/null; do sleep 0.1; done ;;\n\
            *) exec git \"$@\" ;;\nesac\n";
        let bin = lv.sb.join("hangs");
        write(&bin, "git", hangs.as_bytes());
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let args = ["doctor", "--session", "T-1", "--timeout", "12", "--json"];
        let mut doctor = lv.home.cmd(&args);
        doctor.env("PATH", format!("{}:{path}", bin.display()));
        let d = Run::from(doctor.output().unwrap()).with_args(&args).ok();

        assert_check(&d, "repo:tool/checkout", "pass", "ok");
        let fetch = "repo:tool/fetch";
        assert_check(&d, fetch, "unchecked", "timeout");
        assert_eq!(check(&d, fetch)["timeout_ms"], 4000, "a third");
        let longer = "git-strata doctor --session T-1 --repo tool --timeout 48";
        assert_step(&d, fetch, "agent", longer);
        assert_blocked(&d, "repo:tool/chain", fetch);
        assert_blocked(&d, "repo:tool/memory", fetch);
        assert_check(&d, "repo:web/memory", "pass", "empty");
        for c in ["files", "deps", "sync"] {
            assert_blocked(&d, &format!("workspace:{s}/tool/{c}"), fetch);
            assert_status(&d, &format!("workspace:{s}/web/{c}"), "pass");
        }
        assert_status(&d, &format!("workspace:{s}/tool/trees"), "pass");
        assert_status(&d, "repo:web/chain", "pass");
        assert_eq!(d["healthy"], false);
    });
}

#[test]
fn a_scope_keeps_everything_else_out() {
    let lv = Live::new(&["tool", "web"], &[("a.txt", b"one\n")]);
    lv.serve(|_| {
        let a = lv.new_session("T-1", "tool,web");
        // `--repo`: a workspace of that repo alone.
        let b = lv.run(&["new", "--ticket", "T-2", "--repo", "web"]).ok();
        let b = b["manifest"]["id"].as_str().unwrap().to_string();
        // The repos, sessions and workspaces a run names.
        let objects = |scope: &[&str]| {
            let d = lv.run(&[&["doctor", "--json"], scope].concat()).ok();
            assert_eq!(find(&d, "store/integrity").is_some(), scope.is_empty());
            let mut v: Vec<String> = d["checks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["object"].as_str().unwrap().to_string())
                .filter(|o| o.contains(':'))
                .collect();
            v.sort();
            v.dedup();
            v
        };
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        let (sa, sb) = (format!("session:{a}"), format!("session:{b}"));
        let ws = |s: &str, repo: &str| format!("workspace:{s}/{repo}");
        let (tool, web) = ("repo:tool".to_string(), "repo:web".to_string());
        let (at, aw, bw) = (ws(a.as_str(), "tool"), ws(a.as_str(), "web"), ws(&b, "web"));

        let all = [&tool, &web, &sa, &sb, &at, &aw, &bw].map(String::clone);
        assert_eq!(objects(&[]), sorted(all.into()));
        let one = [&tool, &web, &sa, &at, &aw].map(String::clone);
        assert_eq!(objects(&["--session", "T-1"]), sorted(one.into()));
        let repo = [&web, &sa, &sb, &aw, &bw].map(String::clone);
        assert_eq!(objects(&["--repo", "web"]), sorted(repo.into()));
        let both = objects(&["--session", &b, "--repo", "web"]);
        assert_eq!(both, sorted(vec![web, sb, bw]));

        // So is the timing: `new` for both repos names neither, and the two
        // `new`s name no session.
        let timed = |scope: &[&str]| {
            let d = lv.run(&[&["doctor", "--json"], scope].concat()).ok();
            let slow = d["timing"]["slow"].as_array().unwrap().clone();
            let new = |o: &&Value| o["method"] == "new";
            let mut v: Vec<Value> = slow.iter().filter(new).map(|o| o["repo"].clone()).collect();
            v.sort_by_key(Value::to_string);
            v
        };
        assert_eq!(timed(&[]), [json!("web"), Value::Null]);
        assert_eq!(timed(&["--repo", "web"]), [json!("web")]);
        assert_eq!(timed(&["--repo", "tool"]), [Value::Null; 0]);
        assert_eq!(timed(&["--session", "T-1"]), [Value::Null; 0]);

        let refused = |args: &[&str]| {
            let r = lv.run(&[&["doctor"], args].concat());
            assert_eq!(r.code, 1, "{r:?}");
            (r.err_code(), r.env()["error"]["detail"]["reason"].clone())
        };
        assert_eq!(refused(&["--session", "T-9"]).0, "NoSuchSession");
        assert_eq!(refused(&["--repo", "nope"]).0, "NoSuchRepo");
        assert_eq!(
            refused(&["--session", "T-2", "--repo", "tool"]),
            ("NoSuchRepo".into(), json!("not_in_session"))
        );
        assert_eq!(refused(&["--timeout=-1"]).0, "InvalidInput");
    });
}

/// A config the daemon has not applied yet, and the command that applies it.
#[test]
fn an_edited_config_is_applied_by_the_step_given() {
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let config = "daemon/config";
        let file = lv.home.config_dir().join("config.toml");
        let text = fs::read_to_string(&file).unwrap();
        // Edit the file, then run the step. `serve` has no background
        // loops; the step needs the one that reloads.
        let edit_and_step = |text: String| {
            fs::write(&file, text).unwrap();
            let d = look();
            assert_check(&d, config, "warn", "not_applied");
            assert_blocked(&d, "memory/root", config);
            assert_step(&d, config, "agent", "git-strata config reload");
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| strata_daemon::reload::run(core, &|| stop.load(Ordering::SeqCst)));
                let _stop = Stop(&stop);
                run_step(&lv.home, check(&d, config))
            })
        };
        assert_check(&look(), config, "pass", "ok");
        edit_and_step(text.replace("quiet_secs = 0", "quiet_secs = 1")).ok();
        assert_check(&look(), config, "pass", "ok");

        // A change only a restart applies: the step says so, then doctor does.
        let refused = edit_and_step(format!("{text}\n[status]\nparallel = 2\n"));
        assert_eq!(refused.reason(), "restart_required", "{refused:?}");
        let d = look();
        assert_check(&d, config, "warn", "restart_required");
        let c = check(&d, config);
        assert_eq!(c["evidence"]["fields"], json!(["status.parallel"]));
        assert_eq!(c["next"]["by"], "human");
    });
}

#[test]
fn memory_is_local_and_only_explicit_tracked_repositories_get_an_audit() {
    let lv = Live::new(&["api", "sibling"], &[("a", b"fixture")]);
    let id = lv.serve(|_| {
        let id = lv.new_session("T-1", "api");
        lv.requests.lock().unwrap().clear();
        let check_scope = |args: &[&str], expected: &[&str]| {
            let d = lv.run(&[&["doctor", "--json"][..], args].concat()).ok();
            assert_check(&d, "memory/root", "pass", "ok");
            let actual: Vec<_> = d["checks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["check"] == "memory")
                .map(|c| c["object"].as_str().unwrap())
                .collect();
            assert_eq!(actual, expected);
            for name in expected {
                assert_check(&d, &format!("{name}/memory"), "pass", "empty");
            }
        };
        check_scope(&[], &[]);
        check_scope(&["--session", "T-1"], &["repo:api"]);
        check_scope(&["--session", id.as_str(), "--repo", "sibling"], &[]);
        check_scope(&["--repo", "sibling"], &["repo:sibling"]);
        assert!(!lv.root.join("memory").exists());
        let requests = lv.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        assert!(requests.iter().all(|m| m == "daemon_status"));
        id
    });
    await_unlocked(&lv.home);
    let activation = fake(&lv.home, json!({}));
    let d = lv.run(&["doctor", "--json", "--session", id.as_str()]).ok();
    assert_check(&d, "daemon/running", "fail", "daemon_down");
    assert_check(&d, "memory/root", "pass", "ok");
    assert_check(&d, "repo:api/memory", "pass", "empty");
    assert_eq!(activation.connections(), 0);
    assert!(!lv.root.join("memory").exists());
}

#[test]
fn root_findings_are_bounded_redacted_and_never_repaired() {
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|_| lv.new_session("T-1", "api"));
    await_unlocked(&lv.home);
    let tree = lv.root.join("memory");
    let private_dir = |path: &std::path::Path| {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    let inspect = |reason, blocked| {
        let before = Tree::of(&tree);
        let run = lv.run(&["doctor", "--repo", "api", "--json"]);
        let d = run.ok();
        assert_check(&d, "memory/root", "warn", reason);
        assert_no_command(&d, "memory/root");
        assert_eq!(check(&d, "memory/root")["evidence"], json!({}));
        if blocked {
            assert_blocked(&d, "repo:api/memory", "memory/root");
        } else {
            assert_check(&d, "repo:api/memory", "pass", "empty");
        }
        assert!(!run.stdout.contains("private-marker") && run.stderr.is_empty());
        before.assert_same(&tree);
    };
    private_dir(&tree);
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    inspect("memory_root", true);
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o700)).unwrap();
    private_dir(&tree.join("v2"));
    inspect("memory_schema", true);
    fs::rename(tree.join("v2"), tree.join("v1")).unwrap();
    let pending = tree.join("v1/pending");
    private_dir(&pending);
    fs::write(pending.join("private-marker.json"), "private-marker").unwrap();
    let old = SystemTime::now() - Duration::from_secs(15 * 86400);
    fs::File::open(&pending).unwrap().set_modified(old).unwrap();
    inspect("memory_backlog", false);
}

#[test]
fn a_missing_memory_capability_is_reported_by_status_alone() {
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|_| lv.new_session("T-1", "api"));
    let features: Vec<_> = strata_daemon::FEATURES
        .iter()
        .filter(|f| **f != "memory.read.v1")
        .collect();
    let _held = hold_lock(&lv.home);
    let peer = fake(&lv.home, json!({"features":features}));
    let d = lv.run(&["doctor", "--json", "--repo", "api"]).ok();
    assert_check(&d, "daemon/capabilities", "warn", "features_missing");
    assert_eq!(
        check(&d, "daemon/capabilities")["evidence"]["missing"],
        json!(["memory.read.v1"])
    );
    assert_check(&d, "repo:api/memory", "pass", "empty");
    assert_eq!(peer.requests().len(), 2);
    assert!(peer.operations().is_empty());
}

#[test]
fn a_config_change_during_the_timing_call_cannot_redirect_memory_probes() {
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|_| {
        let file = lv.home.config_dir().join("config.toml");
        let redirect = lv.sb.join("different-root");
        fs::create_dir(&redirect).unwrap();
        fs::create_dir(redirect.join("memory")).unwrap();
        fs::set_permissions(redirect.join("memory"), fs::Permissions::from_mode(0o755)).unwrap();
        let original = fs::read_to_string(&file).unwrap();
        let edit = original.replace(lv.root.to_str().unwrap(), redirect.to_str().unwrap());
        let mut hooks = lv.on_request.lock().unwrap();
        hooks.push(("daemon_status".into(), Box::new(|_| {})));
        hooks.push((
            "daemon_status".into(),
            Box::new(move |_| {
                fs::write(file, edit).unwrap();
            }),
        ));
        drop(hooks);
        let d = lv.run(&["doctor", "--repo", "api", "--json"]).ok();
        assert!(lv.on_request.lock().unwrap().is_empty());
        assert_check(&d, "memory/root", "warn", "memory_changed");
        assert_blocked(&d, "repo:api/memory", "memory/root");
    });
}

#[test]
fn exhausted_doctor_budget_leaves_explicit_memory_probes_unchecked() {
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|_| ());
    let d = lv
        .run(&[
            "doctor",
            "--json",
            "--repo",
            "api",
            "--timeout",
            "0.000000001",
        ])
        .ok();
    for id in ["memory/root", "repo:api/memory"] {
        assert_check(&d, id, "unchecked", "timeout");
        assert_eq!(check(&d, id)["timeout_ms"], 0);
    }
    assert_eq!(d["healthy"], false);
    assert!(!lv.root.join("memory").exists());
}

#[test]
fn doctor_does_not_activate_a_peer_that_stops_before_timing() {
    let lv = std::sync::Arc::new(Live::new(&["api"], &[("a", b"fixture")]));
    lv.serve(|_| ());
    let held = std::sync::Mutex::new(Some(hold_lock(&lv.home)));
    let stopped = lv.clone();
    let peer = fake_in_turn(&lv.home, move |_| {
        drop(held.lock().unwrap().take());
        // Finish the simulated shutdown before the CLI can ask for timing.
        await_unlocked(&stopped.home);
        Some(json!({}))
    });
    let d = lv.run(&["doctor", "--repo", "api", "--json"]).ok();
    assert_eq!(
        peer.connections(),
        1,
        "a second connect would activate the daemon"
    );
    assert_eq!(peer.requests()[0]["method"], "daemon_status");
    assert_check(&d, "daemon/running", "fail", "daemon_down");
    assert_eq!(d["timing"]["blocked_by"], "daemon/running");
    assert_check(&d, "memory/root", "pass", "ok");
    assert_check(&d, "repo:api/memory", "pass", "empty");
}
