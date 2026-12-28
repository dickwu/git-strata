//! Request admission, guarded collection and background move stop flags.

use super::*;

const PLAN: &str = "plan-abcdefgh";
const MINE: &str = "s-aaaaaaaa";
const OTHER: &str = "s-bbbbbbbb";

/// What stops a move of `MINE`: one that is a little behind, one that has been
/// for long, and one that `publish` and `sync` need.
const KINDS: [fn() -> StoppedBy; 3] = [behind, long_behind, needed];

fn behind() -> StoppedBy {
    StoppedBy::UserWork(Some(tool_of(MINE)))
}

fn long_behind() -> StoppedBy {
    StoppedBy::OwnPublish(tool_of(MINE))
}

fn needed() -> StoppedBy {
    StoppedBy::Nothing
}

fn tool_of(session: &str) -> Checkout {
    let session = SessionId::try_from(session.to_owned()).unwrap();
    (session, RepoName::try_from("tool".to_owned()).unwrap())
}

fn request(method: &str, params: Value) -> Request {
    let frame = json!({ "id": 1, "method": method, "params": params });
    crate::rpc::parse_request(frame.to_string().as_bytes()).unwrap()
}

fn admit(drain: &Drain, method: &str, params: Value) -> Write {
    let write = drain.admit_request(&request(method, params)).unwrap();
    write.expect("admitted")
}

fn sync(drain: &Drain) -> Write {
    admit(drain, "sync", json!({ "session": OTHER }))
}

/// The requests of a publish of `session`'s `tool`, the cli's checkpoint first.
fn publish_of(session: &str) -> [(&'static str, Value); 4] {
    let batch = json!({ "session": session, "repo": "tool", "checkpoint": 1, "paths": ["a"] });
    let group = json!({ "group": { "id": 0, "batches": [batch] } });
    let before = json!({ "kind": "BeforePublish" });
    let checkpoint = json!({ "session": session, "repo": "tool", "reason": before, "paths": [] });
    [
        ("checkpoint", checkpoint),
        ("publish_plan", group.clone()),
        ("publish_prepare", group.clone()),
        ("publish", group),
    ]
}

fn up(flag: &AtomicBool) -> bool {
    flag.load(Ordering::SeqCst)
}

#[test]
fn guarded_gc_excludes_conflicting_writes_in_both_orders() {
    let drain = Drain::default();
    let gc = json!({ "repo": null, "guarded": true });
    let [_, _, _, publish] = publish_of(MINE);
    let refused = |method, params, reason: &str| {
        let err = drain
            .admit_request(&request(method, params))
            .err()
            .expect("conflicting request admitted");
        assert_eq!(err.code, Code::Busy);
        assert_eq!(err.detail.unwrap()["reason"], reason, "{method}");
    };
    for (method, params) in [
        publish,
        ("publish_execute", json!({ "plan": PLAN })),
        ("push", json!({ "repo": "tool" })),
        (
            "chain_resolve",
            json!({ "repo": "tool", "choice": "Restore" }),
        ),
        ("gc", json!({ "repo": "tool" })),
        ("gc", gc.clone()),
    ] {
        let first = admit(&drain, method, params.clone());
        first.set_phase(Phase::Confirming);
        let why = if method == "gc" {
            "gc_running"
        } else {
            "publishing"
        };
        refused("gc", gc.clone(), why);
        drop(first);

        let collection = admit(&drain, "gc", gc.clone());
        refused(method, params.clone(), "gc_running");
        drop(collection);
        drop(admit(&drain, method, params));
    }
}

#[test]
fn guarded_gc_leaves_dry_runs_reads_and_legacy_admission_alone() {
    let drain = Drain::default();
    let preview = json!({ "repo": null, "store": true, "dry_run": true });
    let _preview = admit(&drain, "gc", preview.clone());
    let _sync = sync(&drain);
    let gc = admit(&drain, "gc", json!({ "repo": null, "guarded": true }));
    drop(admit(&drain, "gc", preview));
    assert!(
        drain
            .admit_request(&request("daemon_status", json!({})))
            .unwrap()
            .is_none()
    );
    assert!(!drain.status().1.to_string().contains("guarded"));
    drop(gc);
    let _publish = admit(&drain, "push", json!({ "repo": "tool" }));
    let _plain = admit(&drain, "gc", json!({ "repo": null }));
}

#[test]
fn a_publish_and_a_sync_stop_a_move_for_good() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let [_, plan, prepare, publish] = publish_of(OTHER);
    for (method, params) in [
        ("sync", json!({ "session": OTHER })),
        publish,
        plan,
        prepare,
        ("publish_execute", json!({ "plan": PLAN })),
        ("push", json!({ "repo": "tool", "shown": null })),
    ] {
        let running = pass.move_flag(behind());
        assert!(!up(&running), "before {method}");
        let write = admit(&drain, method, params);
        assert!(up(&running), "{method}");
        assert!(up(&pass.move_flag(behind())), "none starts during {method}");
        drop(write);
        assert!(up(&running), "what {method} stopped starts over");
    }
    assert!(!up(&pass.move_flag(behind())), "the next one runs");
}

#[test]
fn other_requests_leave_a_move_alone() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let running = pass.move_flag(behind());
    let [(_, publishes_another), ..] = publish_of(OTHER);
    let after_command = json!({
        "session": MINE, "repo": "tool", "reason": { "kind": "ToolCall", "id": "1" }, "paths": []
    });
    let _writes = [
        admit(&drain, "checkpoint", publishes_another),
        admit(&drain, "checkpoint", after_command),
        admit(&drain, "sync", json!({ "session": MINE, "check": true })),
        admit(&drain, "config_reload", json!({})),
    ];
    assert!(!up(&running) && !up(&pass.move_flag(behind())));
}

/// While a human decides, nothing waits for the move. The answer does.
#[test]
fn a_publish_that_waits_for_a_human_lets_a_move_run() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let write = sync(&drain);
    let before = write.set_phase(Phase::Confirming).unwrap();
    let running = pass.move_flag(behind());
    assert!(!up(&running));
    write.set_phase(before);
    assert!(up(&running));
}

/// The checkpoint that is published is on the base the checkout has now. So it
/// stays on that until the publish is over, however long a human takes to decide.
#[test]
fn a_publish_keeps_its_own_checkout_where_it_is() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    for kind in [behind, long_behind] {
        for (method, params) in publish_of(MINE) {
            let running = pass.move_flag(kind());
            assert!(!up(&running), "before {method}");
            let write = admit(&drain, method, params);
            assert!(up(&running), "{method}");
            write.set_phase(Phase::Confirming);
            assert!(up(&pass.move_flag(kind())), "none starts during {method}");
            drop(write);
            assert!(!up(&pass.move_flag(kind())), "after {method}");
        }
    }
}

/// One has waited long enough. Without the other its session cannot publish.
#[test]
fn some_moves_do_not_give_way_to_work_elsewhere() {
    for kind in [long_behind, needed] {
        let drain = Drain::default();
        let pass = drain.background("catch_up").unwrap();
        let running = pass.move_flag(kind());
        let _writes = publish_of(OTHER).map(|(method, params)| admit(&drain, method, params));
        let write = sync(&drain);
        let before = write.set_phase(Phase::Confirming).unwrap();
        write.set_phase(before);
        assert!(!up(&running) && !up(&pass.move_flag(kind())));
    }
}

#[test]
fn a_move_that_a_publish_needs_is_finished_for_it() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let running = pass.move_flag(needed());
    let _writes = publish_of(MINE).map(|(method, params)| admit(&drain, method, params));
    assert!(!up(&running) && !up(&pass.move_flag(needed())));
}

#[test]
fn a_drain_stops_every_move_for_good() {
    for kind in KINDS {
        let drain = Drain::default();
        let pass = drain.background("catch_up").unwrap();
        let running = pass.move_flag(kind());
        let prepare = |on: bool| {
            let params = serde_json::from_value(json!({ "prepare": on })).unwrap();
            drain.command(&params, Vec::new, |_| true).unwrap();
        };
        prepare(true);
        assert!(up(&running) && up(&pass.move_flag(kind())));
        prepare(false);
        assert!(up(&running) && !up(&pass.move_flag(kind())));
    }
}

/// Without a drain before it, as on SIGTERM.
#[test]
fn the_end_of_the_daemon_stops_every_move() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let flags = || KINDS.map(|kind| pass.move_flag(kind()));
    let running = flags();
    assert!(!pass.should_yield());
    drain.finish_serving(false);
    assert!(
        running.iter().all(|flag| up(flag)),
        "what is under way ends"
    );
    assert!(flags().iter().all(|flag| up(flag)), "none starts");
    assert!(pass.should_yield(), "no other repo has its turn");
}

#[test]
fn flags_of_finished_moves_are_forgotten() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    for _ in 0..3 {
        drop(pass.move_flag(behind()));
    }
    assert_eq!(drain.state().moves.len(), 1);
    let _write = sync(&drain);
    assert!(drain.state().moves.is_empty());
}
