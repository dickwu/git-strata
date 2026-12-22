//! Waiting in the daemon's FIFO queue for the flow lock (`--queue`).

use std::fs;
use std::sync::atomic::Ordering;

use serde_json::json;
use strata_handoff::Layout;
use strata_types::{Code, RunId, StrataError};

use super::fixture::{Harness, away, flow, leftover_step, retry_busy};
use crate::cutoff::Clock;
use crate::run::{
    LockRecord, LockScope, LockState, Phase, RunLock, RunStore, TransitionInfo, new_run_file,
    write_cancel_marker,
};
use crate::runner::{NewRun, Resume};
use crate::{Flow, Reason, RunState};

fn queued(settle_secs: u32) -> NewRun {
    NewRun {
        queue: true,
        settle_secs,
        ..NewRun::default()
    }
}

/// One step under the flow lock `build`.
fn locked() -> Flow {
    flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    )
}

fn count(h: &Harness, call: &str) -> usize {
    h.locks.calls.iter().filter(|c| c.starts_with(call)).count()
}

#[test]
fn a_daemon_that_is_away_does_not_end_the_queue_wait() {
    let mut h = Harness::new();
    h.locks.queue_waits = 1;
    h.locks.queue_errors = [
        "daemon_down",
        "daemon_down",
        "starting",
        "draining",
        "upgrading",
        "shutting_down",
        "store_unavailable",
        "socket_closed",
        "client_timeout",
    ]
    .map(away)
    .into();
    let file = h.start_with(&locked(), queued(0)).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(count(&h, "enqueue build"), 11);
    assert_eq!(count(&h, "dequeue build"), 0, "it never left the queue");
    // Later polls wait longer, but never more than 5 s.
    let slept = h.clock.slept().as_secs();
    assert!((20..60).contains(&slept), "slept {slept} s");
}

#[test]
fn a_queue_wait_without_a_daemon_still_ends_at_cancel_interrupt_and_cutoff() {
    let outage = || std::iter::repeat_with(|| away("daemon_down")).take(100_000);
    // The cutoff passes while the daemon is down (the clock starts at 10:00).
    let mut h = Harness::new();
    h.locks.queue_errors = outage().collect();
    let f = flow(
        json!({"lock": "build", "cutoff": "10:30"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    let file = h.start_with(&f, queued(0)).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::CutoffWhileQueued)
    );

    let mut h = Harness::new();
    h.locks.queue_errors = outage().collect();
    write_cancel_marker(&h.context.layout).unwrap();
    let file = h.start_with(&f, queued(0)).unwrap();
    assert_eq!(file.state, RunState::Canceled);

    let mut h = Harness::new();
    h.locks.queue_errors = outage().collect();
    h.interrupt.store(true, Ordering::SeqCst);
    let file = h.start_with(&f, queued(0)).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::Interrupted)
    );
    assert!(!h.home().join("ran").exists());
}

#[test]
fn a_queue_wait_without_a_daemon_ends_when_the_run_is_deleted() {
    let mut h = Harness::new();
    h.locks.queue_errors = std::iter::repeat_with(|| away("daemon_down"))
        .take(50)
        .collect();
    let dir = h.context.layout.run_dir().to_owned();
    h.locks.on_enqueue = Some(Box::new(move || {
        let _ = std::fs::remove_dir_all(&dir);
    }));
    let e = h.start_with(&locked(), queued(0)).unwrap_err();
    assert_eq!(e.code, Code::NoSuchPath, "{e:?}");
    assert_eq!(count(&h, "enqueue build settle=0"), 1);
}

#[test]
fn any_other_queue_error_parks_and_does_not_blame_another_run() {
    let mut h = Harness::new();
    let full = StrataError::new(Code::Busy, "flow lock build queue is full (64)")
        .with_detail(json!({"reason": "flow_lock_queue_full"}));
    h.locks.queue_errors = [full].into();
    let file = h.start_with(&locked(), queued(0)).unwrap();
    assert_eq!(file.state, RunState::Parked);
    let last = file.transitions.last().unwrap();
    assert_eq!(last.reason, Some(Reason::LockUnavailable));
    let summary = last.summary.as_deref().unwrap();
    assert!(!summary.contains("held by another run"), "{summary}");
    assert!(summary.contains("flow_lock_queue_full"), "{summary}");
}

#[test]
fn a_resumed_queue_run_queues_again() {
    let mut h = Harness::new();
    h.locks.queue_waits = 3;
    h.interrupt.store(true, Ordering::SeqCst);
    let file = h.start_with(&locked(), queued(7)).unwrap();
    assert_eq!(file.state, RunState::Parked);

    h.interrupt.store(false, Ordering::SeqCst);
    h.locks.calls.clear();
    let file = h.resume(&locked(), Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(
        count(&h, "enqueue build settle=7"),
        4,
        "{:?}",
        h.locks.calls
    );
}

#[test]
fn run_json_keeps_when_the_queue_wait_began() {
    let mut h = Harness::new();
    h.prepare_detached(&locked(), queued(7)).unwrap();
    let first = h.disk()["queue"].clone();
    assert_eq!(first["settle_secs"], 7);
    let began = first["since_ms"].as_u64().unwrap();

    // A run that never asked to queue has no such record.
    let mut plain = Harness::new();
    plain.start(&locked()).unwrap();
    assert!(plain.disk().get("queue").is_none());

    // Waiting again is a new wait, however long ago the first one began.
    h.clock.set(2026, 12, 21, 9, 0);
    h.resume(&locked(), Resume::default()).unwrap();
    let again = h.disk()["queue"]["since_ms"].as_u64().unwrap();
    assert!(again > began + 2 * 86_400_000, "{began} then {again}");
}

#[test]
fn a_queue_wait_that_ends_at_the_same_cutoff_again_is_not_announced_again() {
    let mut h = Harness::new();
    h.locks.queue_waits = usize::MAX;
    let f = flow(
        json!({"lock": "build", "cutoff": "10:30"}),
        json!([{"name": "one", "run": "true"}]),
    );
    h.start_with(&f, queued(0)).unwrap();
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    let last = file.transitions.last().unwrap();
    assert_eq!(last.reason, Some(Reason::CutoffWhileQueued));
    let parked = ("flow.parked".to_owned(), Some("cutoff_while_queued".into()));
    assert_eq!(h.notifier.events(), [parked]);
}

#[test]
fn a_queue_run_whose_runner_died_waits_its_turn_again() {
    let mut h = Harness::new();
    let f = flow(
        json!({"lock": "build", "lock_hold_secs": 0}),
        json!([{"name": "one", "run": "true"}]),
    );
    h.prepare_detached(&f, queued(7)).unwrap();
    let layout = h.context.layout.clone();
    retry_busy(|| {
        let lock = RunLock::acquire(&layout)?;
        let mut store = RunStore::open(&layout, &lock)?;
        let info = TransitionInfo::default();
        store.transition(&h.clock, RunState::Running, None, info, false, |file| {
            file.locks.push(LockRecord {
                name: "build".into(),
                scope: LockScope::Flow,
                lease_id: Some("lease-build".into()),
                state: LockState::Active,
            });
        })
    })
    .unwrap();

    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    // Its lease may still be alive: with a hold of 0, stopping would drop it.
    assert_eq!(
        h.locks.calls,
        ["enqueue build settle=7", "acquire build", "release build"]
    );
    let states: Vec<_> = file.transitions.iter().map(|t| t.to).collect();
    use RunState::*;
    assert_eq!(
        states,
        [Queued, Running, Parked, Queued, Running, Completed]
    );
    assert_eq!(h.notifier.events(), [("flow.completed".to_owned(), None)]);
}

#[test]
fn a_waiter_does_not_start_beside_the_step_of_a_run_that_lost_the_lock() {
    let mut h = Harness::new();
    // Another run's runner died; its step did not.
    let lapsed = RunId::try_from("r-abcdefgh24".to_owned()).unwrap();
    let step = leftover_step();
    let layout = Layout::new(h.home(), lapsed.clone());
    fs::create_dir_all(layout.run_dir()).unwrap();
    {
        let lock = RunLock::acquire(&layout).unwrap();
        let now = h.clock.now();
        let today = h.clock.local(now).unwrap().date();
        let mut file = new_run_file(lapsed.clone(), "other".into(), now, today, "slow".into());
        file.cursor.phase = Phase::Running;
        file.cursor.pgid = Some(step.id() as i32);
        RunStore::create(&layout, &lock, file).unwrap();
    }
    h.locks.lapsed_run = Some(lapsed);
    // The step ends during the third poll.
    let gone = h.home().join("gone");
    let mut step = Some(step);
    let mut polls = 0;
    h.locks.on_enqueue = Some(Box::new(move || {
        polls += 1;
        if polls == 3 {
            let mut step = step.take().unwrap();
            step.kill().unwrap();
            // The group exists until its leader is reaped.
            fs::write(&gone, "").unwrap();
            step.wait().unwrap();
        }
    }));
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "test -e {{ home }}/gone"}]),
    );
    let file = h.start_with(&f, queued(0)).unwrap();
    assert_eq!(file.state, RunState::Completed, "{:?}", file.steps);
    assert_eq!(count(&h, "enqueue build settle=0"), 3);
    assert_eq!(count(&h, "acquire build"), 1);
}
