mod support;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use support::{FakeDaemon, Home, Run};

fn data(behind: Option<u32>, unpublished: bool) -> Value {
    json!({"session":"s-abcdefgh","upstream":{"clean":false,"repos":{"tool":{
        "following":true,"behind":behind,"unchecked":behind.is_none(),"capped":false,"diverged":false,
        "base_head":"1111111111111111111111111111111111111111","unpublished":unpublished
    }}}})
}
fn hook(home: &Home, active: bool) -> Run {
    warm_executable(home);
    let start = Instant::now();
    let mut child = home
        .cmd(&["sync", "--check", "--hook"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"cwd":home.path(),"stop_hook_active":active})
    )
    .unwrap();
    hook_output_within_deadline(child, start)
}

fn hook_output_within_deadline(mut child: Child, start: Instant) -> Run {
    // Five-second hook contract, plus process scheduling/loader margin.
    let limit = Duration::from_millis(5750);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("hook exceeded {limit:?}; killed and reaped child: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        start.elapsed() < limit,
        "hook deadline exceeded: {:?}",
        start.elapsed()
    );
    child.wait_with_output().unwrap().into()
}
fn silent(run: Run) {
    assert_eq!(run.code, 0, "{run:?}");
    assert!(run.stdout.is_empty(), "{run:?}");
    assert!(run.stderr.is_empty(), "{run:?}");
}

// macOS can spend over a second validating a freshly linked executable
// before main runs. Time the hook after that one-time loader work.
fn warm_executable(home: &Home) {
    static WARM: std::sync::Once = std::sync::Once::new();
    WARM.call_once(|| {
        assert_eq!(home.run(&["--version"]).code, 0);
    });
}

#[test]
fn old_daemon_unknown_method_mapping() {
    let home = Home::new();
    let fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":false,"error":{"rpc":"UnknownMethod","message":"unknown"}}),
    );
    let r = home.run(&["sync", "--check"]);
    assert_eq!(r.err_code(), "Unsupported");
    assert_eq!(r.reason(), "daemon_too_old");
    assert_eq!(fake.operations()[0]["method"], "sync");
}

#[test]
fn sync_forwards_all_flags_and_noncheck_to_daemon() {
    let home = Home::new();
    let fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":true,"data":q["params"]}),
    );
    let out = home
        .run(&[
            "sync",
            "--session",
            "s-abcdefgh",
            "--repo",
            "tool,front",
            "--no-fetch",
            "--resolved",
            "a",
            "--keep",
            "b",
            "--target",
            "1111111111111111111111111111111111111111",
            "--generation",
            "4",
            "--accept-diverged",
        ])
        .ok();
    assert_eq!(out["check"], false);
    assert_eq!(out["fetch"], false);
    assert_eq!(out["repos"], json!(["tool", "front"]));
    assert_eq!(out["resolved"], json!(["a"]));
    assert_eq!(out["keep"], json!(["b"]));
    assert_eq!(out["generation"], 4);
    assert_eq!(out["accept_diverged"], true);
    assert_eq!(fake.operations().len(), 1);
}

/// The daemon decides whether a resolution needs target/generation: a saved
/// conflict report requires both; named legacy acknowledgements (including
/// behind/diverged workspaces without a report and non-following repos) do not.
#[test]
fn resolution_binding_is_left_to_the_daemon() {
    let home = Home::new();
    let fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":true,"data":q["params"]}),
    );
    for flag in ["--keep", "--resolved"] {
        let out = home.run(&["sync", flag, "a"]).ok();
        assert_eq!(out["target"], Value::Null);
        assert_eq!(out["generation"], Value::Null);
        let r = home.run(&[
            "sync",
            flag,
            "a",
            "--target",
            "1111111111111111111111111111111111111111",
        ]);
        assert_eq!(r.err_code(), "InvalidInput");
    }
    assert_eq!(fake.operations().len(), 2);
}

#[test]
fn hook_blocks_once_with_unpublished_and_behind() {
    let home = Home::new();
    let fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":true,"data":data(Some(3),true)}),
    );
    let out = hook(&home, false);
    assert_eq!(out.code, 0);
    assert!(out.stderr.is_empty());
    let block: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(block["decision"], "block");
    assert!(
        block["reason"]
            .as_str()
            .unwrap()
            .contains("cd ~ && git-strata sync --session s-abcdefgh --resolved PATH")
    );
    assert!(
        block["reason"]
            .as_str()
            .unwrap()
            .contains("main moved 3 commits since your base in tool")
    );
    assert_eq!(fake.operations()[0]["params"]["hook"], true);
    assert_eq!(fake.operations()[0]["params"]["check"], true);
    assert_eq!(fake.operations()[0]["params"]["fetch"], false);
    silent(hook(&home, true));
    assert_eq!(fake.operations().len(), 1);
}

#[test]
fn hook_cold_cache_does_not_block() {
    let home = Home::new();
    let _fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":true,"data":data(None,true)}),
    );
    silent(hook(&home, false));
}

#[test]
fn hook_clean_behind_does_not_block() {
    let home = Home::new();
    let _fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":true,"data":data(Some(3),false)}),
    );
    silent(hook(&home, false));
}

#[test]
fn hook_silent_outside_workspace_or_daemon_down() {
    let home = Home::new();
    silent(hook(&home, false));
    let _fake = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"],"ok":false,"error":{"code":"NoSuchSession","message":"outside"}}),
    );
    silent(hook(&home, false));
    silent(home.run(&["sync", "--hook"]));
}

fn stalled(trickle: bool) {
    let home = Home::new();
    warm_executable(&home);
    let listener = UnixListener::bind(home.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (done, until_done) = mpsc::channel();
    let t = std::thread::spawn(move || {
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if until_done.recv_timeout(Duration::from_millis(10))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        return false;
                    }
                }
                Err(e) => panic!("accept fake daemon connection: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(!line.is_empty(), "hook did not send a request");
        // Keep the peer open until the test ends. Closing near five seconds
        // would let a hook with no deadline pass merely because it saw EOF.
        while until_done.recv_timeout(Duration::from_millis(100)) == Err(RecvTimeoutError::Timeout)
        {
            if trickle && stream.write_all(b" ").is_err() {
                break;
            }
        }
        true
    });
    let out = hook(&home, false);
    let _ = done.send(());
    assert!(
        t.join().unwrap(),
        "hook never connected to the stalled daemon"
    );
    silent(out);
}
#[test]
fn hook_exits_0_on_accepting_silent_daemon() {
    stalled(false);
}
#[test]
fn hook_exits_0_on_trickling_reply() {
    stalled(true);
}

#[test]
fn hook_process_deadline_covers_stalled_stdin() {
    let home = Home::new();
    warm_executable(&home);
    let start = Instant::now();
    let mut child = home
        .cmd(&["sync", "--check", "--hook"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    silent(hook_output_within_deadline(child, start));
    drop(input);
}

#[test]
fn hook_deps_conflicts_and_following_rules() {
    let mut v = data(Some(0), true)["upstream"].clone();
    v["repos"]["tool"]["deps"] = json!({"proposal":1,"mode":"apply","state":"installing","from":"a".repeat(64),"to":"b".repeat(64),"summary":"react 18.2.0→18.3.1"});
    let reason = |v: &Value| reason_of(v, false);
    assert!(
        reason(&v)
            .unwrap()
            .contains("main's dependencies changed in tool (react 18.2.0→18.3.1)")
    );
    v["repos"]["tool"]["unpublished"] = json!(false);
    assert!(reason(&v).is_none());
    v["repos"]["tool"]["auto"] = json!({"source":"main","state":"deferred","reason":"conflicts","since":"2026-11-02T00:00:00Z","attempts":1});
    assert!(reason(&v).is_some());
    v["repos"]["tool"].as_object_mut().unwrap().remove("auto");
    v["repos"]["tool"]["conflicts"] = json!(["src/a"]);
    assert!(reason(&v).is_some());
    v["repos"]["tool"]["following"] = json!(false);
    assert!(reason(&v).is_none());
}

#[test]
fn retained_conflict_blocks_at_zero_even_with_a_clean_tracker_and_an_old_fix() {
    let mut v = data(Some(0), false)["upstream"].clone();
    let u = &mut v["repos"]["tool"];
    u["conflicts"] = json!(["src/generated.json", "path with spaces", "-other"]);
    u["fix"] = json!("cd ~ && git-strata sync --session s-abcdefgh --repo tool");
    let legacy = reason_of(&v, false).unwrap();
    assert!(legacy.contains("regenerate"), "{legacy}");
    assert!(legacy.contains(
        "--repo tool --resolved src/generated.json --resolved 'path with spaces' --resolved=-other"
    ));
    assert!(!legacy.contains("--repo tool`"));
    assert!(!legacy.contains("dependencies changed"));
    v["repos"]["tool"]["conflicts_regenerable"] = json!(true);
    v["repos"]["tool"]["conflicts_escalation_new"] = json!(true);
    let first = reason_of(&v, true).unwrap();
    assert!(first.contains("Regenerate") && first.contains(&"1".repeat(40)));
    assert!(first.contains("active before editing") && !first.contains("cd back"));
    v["repos"]["tool"]["conflicts_escalation_new"] = json!(false);
    assert_eq!(reason_of(&v, false), None);
    v["repos"]["tool"]["behind"] = json!(2);
    v["repos"]["tool"]["unpublished"] = json!(true);
    assert_eq!(reason_of(&v, false), None, "no generic sync fallback");
}

#[test]
fn hook_hands_back_current_generated_and_blocked_repos_independently() {
    let mut v = data(Some(5), true)["upstream"].clone();
    let path = "src/constants/permissionMap/generated.json";
    let base = "1".repeat(40);
    v["repos"]["admin"] = data(Some(0), false)["upstream"]["repos"]["tool"].clone();
    let admin = &mut v["repos"]["admin"];
    admin["main"] = json!({"head":base, "tree":"3".repeat(40)});
    admin["conflicts"] = json!([path]);
    admin["retained_generated"] = json!([{
        "path": path, "pattern": "src/constants/**",
        "target": base, "retained_at": "2026-12-14T16:15:23Z"
    }]);
    admin["conflicts_escalation_new"] = json!(true);
    v["repos"]["tool"]["auto"] = json!({
        "source":"main", "state":"deferred", "reason":"conflicts",
        "since":"2026-12-14T14:59:00Z", "attempts":6,
        "detail":{"paths":["src/utils/staffPermissions.test.ts"],"count":1},
        "target":{"head":"2".repeat(40),"tree":"4".repeat(40)},
        "escalated_at":"2026-12-14T15:00:00Z", "escalation_new":true
    });
    let notice = reason_of(&v, false).unwrap();
    assert!(notice.contains("Regenerate") && notice.contains("verify the output"));
    assert!(notice.contains("rm.regenerable src/constants/**"));
    assert!(notice.contains(&base));
    assert!(notice.contains(&format!("--repo admin --resolved {path}")));
    assert!(notice.contains("Auto-sync blocked in tool") && notice.contains("5 commits behind"));
    assert!(notice.contains("--repo tool` for the conflict report"));
    v["repos"]["tool"]["auto"]["escalation_new"] = json!(false);
    let kept_only = reason_of(&v, false).unwrap();
    assert!(kept_only.contains(path) && !kept_only.contains("Auto-sync blocked"));
    v["repos"]["admin"]["conflicts_escalation_new"] = json!(false);
    assert_eq!(reason_of(&v, false), None);
}

#[test]
fn hook_uses_the_recorded_rule_even_with_other_kept_files_and_a_newer_base() {
    let mut v = data(Some(0), false)["upstream"].clone();
    let u = &mut v["repos"]["tool"];
    let target = "a".repeat(40);
    let fix = "cd ~ && git-strata sync --session s-abcdefgh --repo tool --resolved 'gen/map file.json' --resolved other";
    u["conflicts"] = json!(["gen/map file.json", "other"]);
    u["conflicts_regenerable"] = json!(false);
    u["retained_generated"] = json!([{
        "path": "gen/map file.json", "pattern": "gen/*.json",
        "target": target, "retained_at": "2026-12-14T16:15:23Z"
    }]);
    u["fix"] = json!(fix);
    let notice = reason_of(&v, false).unwrap();
    assert!(notice.contains("gen/map file.json (rm.regenerable gen/*.json"));
    assert!(notice.contains(&target) && notice.contains(&"1".repeat(40)));
    assert!(notice.contains("against the new base") && notice.contains("verify the output"));
    assert!(notice.contains("merge the other kept files"));
    assert!(notice.contains(fix));
}

#[test]
fn hook_distinguishes_shared_files_from_confirmed_overlaps_and_respects_the_latch() {
    let mut v = data(Some(2), true)["upstream"].clone();
    let reason = |v: &Value| reason_of(v, false);
    // Before preview fields existed, the ordinary behind warning still applied.
    assert!(reason(&v).unwrap().contains("main moved 2 commits"));
    let target = "2".repeat(40);
    let u = &mut v["repos"]["tool"];
    u["main"] = json!({"head":target,"tree":"3".repeat(40)});
    u["shared_paths"] = json!(["src/a", "src/b"]);
    u["shared_count"] = json!(3);
    u["overlap_escalation_new"] = json!(true);
    let shared = reason(&v).unwrap();
    assert!(shared.contains(&target) && shared.contains("src/a, src/b (+1 more)"));
    assert!(shared.contains("also changed") && shared.contains("in tool"));
    assert!(!shared.contains("Overlapping"));
    assert!(!shared.contains("blocked") && !shared.contains("--resolved"));
    v["repos"]["tool"]["overlap_escalation_new"] = json!(false);
    assert_eq!(reason(&v), None, "no repeated generic behind warning");
    v["repos"]["tool"]["overlap_paths"] = json!(["src/b"]);
    v["repos"]["tool"]["overlap_escalation_new"] = json!(true);
    let confirmed = reason_of(&v, true).unwrap();
    assert!(confirmed.contains("Overlapping edits in src/b"));
    assert!(confirmed.contains("--repo tool") && confirmed.contains("active before editing"));
    assert!(!confirmed.contains("blocked") && !confirmed.contains("--resolved"));
    v["repos"]["tool"]["overlap_escalation_new"] = json!(false);
    assert_eq!(reason(&v), None);
    v["repos"]["tool"]["auto"] = escalated_auto();
    assert!(reason(&v).unwrap().contains("open_files"));
    v["repos"]["tool"]["auto"]["reason"] = json!("conflicts");
    v["repos"]["tool"]["overlap_escalation_new"] = json!(true);
    let blocked = reason(&v).unwrap();
    assert!(
        blocked.contains("Auto-sync blocked") && blocked.contains("Overlapping edits in src/b")
    );
    assert_eq!(blocked.matches("git-strata sync").count(), 1);
    v["repos"]["tool"]["auto"]["escalation_new"] = json!(false);
    v["repos"]["tool"]["overlap_escalation_new"] = json!(false);
    assert_eq!(reason(&v), None);
}

#[test]
fn conflict_hook_names_target_and_paths_once_even_with_unpublished_work() {
    let home = Home::new();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let _fake = FakeDaemon::start(&home.socket(), move |q| {
        if q["method"] == "daemon_status" {
            return json!({"id":q["id"],"ok":true,"data":{}});
        }
        let mut d = data(Some(3), true);
        d["upstream"]["repos"]["tool"]["auto"] = json!({
            "source":"main", "state":"deferred", "reason":"conflicts",
            "since":"2026-12-14T15:51:00Z", "attempts":1,
            "detail":{"paths":["src/a","src/b"],"count":2},
            "target":{"head":"2".repeat(40),"tree":"3".repeat(40)},
            "escalated_at":"2026-12-14T15:52:00Z",
            "escalation_new": calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0
        });
        json!({"id":q["id"],"ok":true,"data":d})
    });
    let reason = hook_reason(&home);
    for word in [
        "tool",
        "3 commits behind",
        "src/a",
        "src/b",
        &"2".repeat(40),
        "--session s-abcdefgh --repo tool",
        "--resolved PATH",
        "--target HEAD --generation N",
    ] {
        assert!(reason.contains(word), "{reason}");
    }
    assert!(!reason.contains("holders"));
    silent(hook(&home, false));
}

#[test]
fn hook_ignores_regular_timeout_flag_and_environment() {
    let home = Home::new();
    let _fake = FakeDaemon::start(&home.socket(), |q| {
        std::thread::sleep(Duration::from_millis(150));
        json!({"id":q["id"],"ok":true,"data":data(Some(3),true)})
    });
    for extra in [vec!["--timeout", "0.001"], vec![]] {
        let args = [vec!["sync", "--check", "--hook"], extra].concat();
        let mut child = home
            .cmd(&args)
            .env("GIT_STRATA_TIMEOUT", "invalid-and-ignored")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"cwd":home.path(),"stop_hook_active":false})
        )
        .unwrap();
        let result: Run = child.wait_with_output().unwrap().into();
        assert_eq!(result.code, 0);
        assert!(result.stderr.is_empty());
        let value: Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(value["decision"], "block");
    }
}

#[test]
fn stuck_hook_blocks_clean_workspace_once_and_does_not_offer_sync_when_not_following() {
    let home = Home::new();
    let _fake = FakeDaemon::start(&home.socket(), |q| {
        let mut d = data(Some(0), false);
        let u = &mut d["upstream"]["repos"]["tool"];
        u["following"] = json!(false);
        u["auto"] = json!({"source":"main","state":"deferred","reason":"open_files","since":"2026-11-03T12:00:00Z","attempts":3,"escalated_at":"2026-11-03T12:06:00Z","escalation_new":true,"detail":{"holders":[{"pid":123,"command":"node","hold":"cwd","path":"."}],"count":1}});
        json!({"id":q["id"],"ok":true,"data":d})
    });
    let r = hook(&home, false);
    let block: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(block["decision"], "block");
    let reason = block["reason"].as_str().unwrap();
    assert!(reason.contains("ask the user") && reason.contains("node[123] cwd"));
    assert!(!reason.contains("git-strata sync"));
    silent(hook(&home, true));
}

#[test]
fn stuck_hook_keeps_base_notes_on_stderr_and_resolves_the_sync_session() {
    let home = Home::new();
    let _fake = FakeDaemon::start(&home.socket(), |q| {
        let mut d = data(Some(0), false);
        d["base_warnings"] = json!(["tool: base commits not on origin"]);
        d["upstream"]["repos"]["tool"]["auto"] = json!({
            "source": "main", "state": "deferred", "reason": "recent_writes",
            "since": "2026-11-03T12:00:00Z", "attempts": 3,
            "escalation_new": true, "detail": {"path": "src/a.rs", "age_secs": 2}
        });
        json!({"id": q["id"], "ok": true, "data": d})
    });
    let run = hook(&home, false);
    assert_eq!(run.code, 0);
    assert_eq!(run.stderr, "note: tool: base commits not on origin\n");
    assert_eq!(run.stdout.lines().count(), 1);
    let block: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(block["decision"], "block");
    let reason = block["reason"].as_str().unwrap();
    assert!(reason.contains("cd ~ && git-strata sync --session s-abcdefgh"));
    assert!(!reason.contains("<session"));
    silent(hook(&home, true));
}

// ---- p1-autoclose §8: a session the daemon left open ----

fn reason_of(v: &Value, done: bool) -> Option<String> {
    git_strata::sync::block_reason(&serde_json::from_value(v.clone()).unwrap(), done)
}

fn escalated_auto() -> Value {
    json!({
        "source": "main", "state": "deferred", "reason": "open_files",
        "since": "2026-11-03T12:00:00Z", "attempts": 3,
        "escalated_at": "2026-11-03T12:06:00Z", "escalation_new": true,
        "detail": {"holders": [{"pid": 123, "command": "node", "hold": "cwd", "path": "."}], "count": 1}
    })
}

/// What the hook says for the fake daemon on `home`.
fn hook_reason(home: &Home) -> String {
    let run = hook(home, false);
    assert_eq!(run.code, 0, "{run:?}");
    let block: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|e| panic!("{e}: {run:?}"));
    assert_eq!(block["decision"], "block", "{run:?}");
    block["reason"].as_str().unwrap().to_string()
}

/// A `Moved` session: its base holds its own publish, so `behind` is 0, and a
/// cold Tracker's absent `unpublished` cannot make the hook speak.
#[test]
fn hook_silent_for_a_moved_session_with_cold_tracker() {
    let mut v = data(Some(0), true)["upstream"].clone();
    v["repos"]["tool"]
        .as_object_mut()
        .unwrap()
        .remove("unpublished");
    assert_eq!(reason_of(&v, false), None);
    assert_eq!(reason_of(&v, true), None);
}

/// Deferred, open files or `not_pushed`: behind by at least its own publish.
/// The sync is the way on, so the hook names it, Tracker warm or cold.
#[test]
fn hook_names_main_moved_for_a_deferred_session_left_open() {
    let mut v = data(Some(1), true)["upstream"].clone();
    let reason = reason_of(&v, true).expect("the hook speaks");
    assert!(
        reason.contains("main moved 1 commits since your base in tool"),
        "{reason}"
    );
    assert!(
        reason.contains("cd ~ && git-strata sync --session <session-id>"),
        "{reason}"
    );
    v["repos"]["tool"]
        .as_object_mut()
        .unwrap()
        .remove("unpublished");
    assert_eq!(reason_of(&v, true), Some(reason));
}

/// The daemon leaves a finished session behind main, so the hook does not send
/// the agent back into it at every stop, nor before a pass has seen the mark. One
/// that is not finished it still tells, and one whose own publish has moved main.
#[test]
fn hook_leaves_a_finished_session_behind() {
    let mut v = data(Some(1), true)["upstream"].clone();
    for (source, waits, leaves) in [
        ("main", "session_idle", true),
        ("main", "pending", true),
        ("publish", "pending", false),
    ] {
        v["repos"]["tool"]["auto"] = json!({
            "source": source, "state": "waiting", "reason": waits,
            "since": "2026-12-24T12:00:00Z", "attempts": 0
        });
        assert_eq!(reason_of(&v, true).is_none(), leaves, "{source} {waits}");
        let reason = reason_of(&v, false).expect("the hook speaks");
        assert!(reason.contains("main moved 1 commits"), "{reason}");
    }
}

/// An agent that cds back is a cwd holder, and its later `rm` refuses
/// `OpenFiles`: for a done session the sentences stop at the sync.
#[test]
fn hook_for_a_done_session_never_says_cd_back_or_publish() {
    let behind = data(Some(1), true)["upstream"].clone();
    let mut escalated = data(Some(0), false)["upstream"].clone();
    escalated["repos"]["tool"]["auto"] = escalated_auto();
    for v in [&behind, &escalated] {
        let reason = reason_of(v, true).expect("the hook speaks");
        assert!(!reason.contains("cd back"), "{reason}");
        assert!(!reason.contains("publish"), "{reason}");
        assert!(
            reason.contains("cd ~ && git-strata sync --session <session-id>"),
            "{reason}"
        );
    }

    // The control: with no done mark, today's sentences.
    let reason = reason_of(&behind, false).expect("the hook speaks");
    assert!(
        reason.contains(", cd back to the workspace, resolve any conflicts it returns"),
        "{reason}"
    );
    assert!(reason.contains("re-run checks, then publish."), "{reason}");
    let reason = reason_of(&escalated, false).expect("the hook speaks");
    assert!(
        reason.contains(" and cd back into the workspace."),
        "{reason}"
    );

    // End to end: the hook reads the reply's mark.
    let home = Home::new();
    let _fake = FakeDaemon::start(&home.socket(), |q| {
        let mut d = data(Some(1), true);
        d["mark"] = json!({"state": "done"});
        json!({"id": q["id"], "ok": true, "data": d})
    });
    let reason = hook_reason(&home);
    assert!(
        reason.contains("main moved 1 commits since your base in tool"),
        "{reason}"
    );
    assert!(
        reason.contains("cd ~ && git-strata sync --session s-abcdefgh"),
        "{reason}"
    );
    assert!(
        reason.contains("This session is marked done: stay out of the workspace"),
        "{reason}"
    );
    assert!(!reason.contains("cd back"), "{reason}");
    assert!(!reason.contains("publish"), "{reason}");

    // An older daemon's reply has no `mark`, and gets the old words.
    let old = Home::new();
    let _old_fake = FakeDaemon::start(
        &old.socket(),
        |q| json!({"id": q["id"], "ok": true, "data": data(Some(1), true)}),
    );
    let reason = hook_reason(&old);
    assert!(reason.contains("cd back to the workspace"), "{reason}");
    assert!(reason.contains("re-run checks, then publish."), "{reason}");
}

/// Publishing elsewhere than main is not `behind` main in any way a sync fixes;
/// only a stuck rebase speaks, and it offers no sync.
#[test]
fn hook_silent_for_a_split_branch_repo() {
    let mut v = data(Some(3), true)["upstream"].clone();
    v["repos"]["tool"]["following"] = json!(false);
    assert_eq!(reason_of(&v, false), None);
    assert_eq!(reason_of(&v, true), None);
    v["repos"]["tool"]["auto"] = escalated_auto();
    for done in [false, true] {
        let reason = reason_of(&v, done).expect("the hook speaks");
        assert!(reason.contains("non-following"), "{reason}");
        assert!(!reason.contains("git-strata sync"), "{reason}");
    }
}

/// A session with forks is not told that main moved. When its own publish
/// cannot move it, the daemon sends the command, and the hook passes it on.
#[test]
fn hook_offers_the_sync_to_a_session_held_by_its_forks_only_when_its_own_move_is_stuck() {
    let mut v = data(Some(3), true)["upstream"].clone();
    let tool = &mut v["repos"]["tool"];
    tool["following"] = json!(false);
    tool["held_by_forks"] = json!(true);
    tool.as_object_mut().unwrap().remove("fix");
    assert_eq!(reason_of(&v, false), None);

    let command = "cd ~ && git-strata sync --session s-abcdefgh --repo tool";
    v["repos"]["tool"]["fix"] = json!(command);
    v["repos"]["tool"]["auto"] = escalated_auto();
    let conflicts = json!({ "paths": ["src/a.rs"], "count": 1 });
    for blocked in [false, true] {
        if blocked {
            let auto = &mut v["repos"]["tool"]["auto"];
            auto["reason"] = json!("conflicts");
            auto["detail"] = conflicts.clone();
        }
        let reason = reason_of(&v, false).expect("the hook speaks");
        assert!(
            reason.contains("cd ~ && git-strata sync --session"),
            "{reason}"
        );
        assert!(!reason.contains("non-following"), "{reason}");
        assert!(!reason.contains("main moved"), "{reason}");
    }
}
