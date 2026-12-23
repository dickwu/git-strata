//! `Background::stop_flag`: when a background move gives way to user work.

use super::*;

const PLAN: &str = "plan-abcdefgh";

fn request(method: &str, params: Value) -> Request {
    let frame = json!({ "id": 1, "method": method, "params": params });
    crate::rpc::parse_request(frame.to_string().as_bytes()).unwrap()
}

fn admit(drain: &Drain, method: &str, params: Value) -> Write {
    let write = drain.admit_request(&request(method, params)).unwrap();
    write.expect("admitted")
}

fn sync(drain: &Drain) -> Write {
    admit(drain, "sync", json!({ "session": "s-aaaaaaaa" }))
}

fn up(flag: &AtomicBool) -> bool {
    flag.load(Ordering::SeqCst)
}

#[test]
fn a_publish_and_a_sync_stop_a_move_for_good() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let group = json!({ "group": { "id": 0, "batches": [] } });
    for (method, params) in [
        ("sync", json!({ "session": "s-aaaaaaaa" })),
        ("publish", group.clone()),
        ("publish_plan", group.clone()),
        ("publish_prepare", group),
        ("publish_execute", json!({ "plan": PLAN })),
        ("push", json!({ "repo": "tool", "shown": null })),
    ] {
        let running = pass.stop_flag();
        assert!(!up(&running), "before {method}");
        let write = admit(&drain, method, params);
        assert!(up(&running), "{method}");
        assert!(up(&pass.stop_flag()), "none starts during {method}");
        drop(write);
        assert!(up(&running), "what {method} stopped starts over");
    }
    assert!(!up(&pass.stop_flag()), "the next one runs");
}

#[test]
fn other_requests_leave_a_move_alone() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let running = pass.stop_flag();
    let checkpoint = json!({
        "session": "s-aaaaaaaa", "repo": "tool", "reason": { "kind": "BeforePublish" }, "paths": []
    });
    let check = json!({ "session": "s-aaaaaaaa", "check": true });
    let _writes = [
        admit(&drain, "checkpoint", checkpoint),
        admit(&drain, "sync", check),
        admit(&drain, "config_reload", json!({})),
    ];
    assert!(!up(&running) && !up(&pass.stop_flag()));
}

/// While a human decides, nothing waits for the move. The answer does.
#[test]
fn a_publish_that_waits_for_a_human_lets_a_move_run() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let write = sync(&drain);
    let before = write.set_phase(Phase::Confirming).unwrap();
    let running = pass.stop_flag();
    assert!(!up(&running));
    write.set_phase(before);
    assert!(up(&running));
}

#[test]
fn a_request_that_hangs_does_not_hold_moves_back_for_good() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let write = sync(&drain);
    assert!(up(&pass.stop_flag()));
    let row = |state: &mut State| {
        let row = state.inflight.get_mut(&write.id).unwrap();
        row.started_at -= USER_WORK_FIRST;
    };
    row(&mut drain.state());
    assert!(!up(&pass.stop_flag()));
}

#[test]
fn a_drain_stops_a_move_for_good() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    let running = pass.stop_flag();
    let prepare = |on: bool| {
        let params = serde_json::from_value(json!({ "prepare": on })).unwrap();
        drain.command(&params, Vec::new, |_| true).unwrap();
    };
    prepare(true);
    assert!(up(&running) && up(&pass.stop_flag()));
    prepare(false);
    assert!(up(&running) && !up(&pass.stop_flag()));
}

#[test]
fn flags_of_finished_moves_are_forgotten() {
    let drain = Drain::default();
    let pass = drain.background("catch_up").unwrap();
    for _ in 0..3 {
        drop(pass.stop_flag());
    }
    assert_eq!(drain.state().stop_flags.len(), 1);
    let _write = sync(&drain);
    assert!(drain.state().stop_flags.is_empty());
}
