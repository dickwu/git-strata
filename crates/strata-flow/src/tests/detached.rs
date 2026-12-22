//! `flow run --detach`: the `queued` run its parent leaves on disk, what the
//! child does with it, and a run whose child died before it started.

use std::fs::File;
use std::thread;
use std::time::Duration;

use serde_json::json;

use super::fixture::{Harness, flow};
use crate::runner::{NewRun, Resume};
use crate::{Reason, RunState};

fn abort() -> Resume {
    Resume {
        abort: true,
        ..Resume::default()
    }
}

/// The states a run went through.
fn states(file: &crate::run::RunFile) -> Vec<RunState> {
    file.transitions.iter().map(|t| t.to).collect()
}

#[test]
fn a_queued_run_whose_runner_died_resumes_and_completes() {
    let mut h = Harness::new();
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    let file = h.prepare_detached(&f, NewRun::default()).unwrap();
    assert_eq!(file.state, RunState::Queued);

    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert!(h.home().join("ran").exists());
    assert_eq!(
        states(&file),
        [
            RunState::Queued,
            RunState::Parked,
            RunState::Running,
            RunState::Completed
        ]
    );
    // The stop in between is bookkeeping: nobody is told about it.
    assert_eq!(file.transitions[1].reason, Some(Reason::Interrupted));
    assert_eq!(file.transitions[1].event, None);
    assert_eq!(h.notifier.events(), [("flow.completed".to_owned(), None)]);
}

#[test]
fn aborting_a_queued_run_never_runs_a_step() {
    for extra in [
        json!({"lock": "build"}),
        // The pre-wait used to move the run to `running` and drive it.
        json!({"lock": "build", "wait_until": {"command": "true", "interval_secs": 1}}),
    ] {
        let mut h = Harness::new();
        let f = flow(
            extra,
            json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
        );
        h.prepare_detached(&f, NewRun::default()).unwrap();
        let file = h.resume(&f, abort()).unwrap();
        assert!(!h.home().join("ran").exists(), "step 1 ran");
        assert_eq!(file.state, RunState::Failed);
        assert_eq!(
            file.transitions.last().unwrap().reason,
            Some(Reason::Aborted)
        );
        assert!(h.locks.calls.is_empty(), "{:?}", h.locks.calls);
    }
}

#[test]
fn a_choice_for_a_queued_run_is_applied() {
    let mut h = Harness::new();
    let f = flow(
        json!({}),
        json!([
            {"name": "one", "run": "touch {{ home }}/one"},
            {"name": "two", "run": "touch {{ home }}/two"},
        ]),
    );
    h.prepare_detached(&f, NewRun::default()).unwrap();
    let skip = Resume {
        skip: Some("one".into()),
        ..Resume::default()
    };
    let file = h.resume(&f, skip).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert!(!h.home().join("one").exists());
    assert!(h.home().join("two").exists());
}

#[test]
fn the_detached_child_drives_the_run_its_parent_prepared() {
    // With the queue, and with one plain attempt at the lock.
    for queue in [true, false] {
        let mut h = Harness::new();
        let f = flow(
            json!({"lock": "build"}),
            json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
        );
        let new = NewRun {
            queue,
            ..NewRun::default()
        };
        assert_eq!(h.prepare_detached(&f, new).unwrap().state, RunState::Queued);
        assert!(h.locks.calls.is_empty(), "the child takes the lock");
        let file = h.run_detached(&f).unwrap();
        assert_eq!(file.state, RunState::Completed);
        assert_eq!(
            states(&file),
            [RunState::Queued, RunState::Running, RunState::Completed]
        );
        assert!(h.home().join("ran").exists());
        let queued = h.locks.calls.iter().any(|c| c.starts_with("enqueue"));
        assert_eq!(queued, queue, "{:?}", h.locks.calls);
        // A second child finds a finished run and leaves it alone.
        let again = h.run_detached(&f).unwrap();
        assert_eq!(again, file);
    }
}

#[test]
fn a_run_canceled_before_its_child_started_never_runs() {
    let mut h = Harness::new();
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    h.prepare_detached(&f, NewRun::default()).unwrap();
    crate::run::write_cancel_marker(&h.context.layout).unwrap();
    let file = h.run_detached(&f).unwrap();
    assert_eq!(file.state, RunState::Canceled);
    assert!(!h.home().join("ran").exists());
    assert!(h.locks.calls.is_empty(), "{:?}", h.locks.calls);
}

#[test]
fn a_detached_run_that_finds_the_lock_busy_parks() {
    let mut h = Harness::new();
    h.locks.busy.insert("build".into());
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "true"}]),
    );
    h.prepare_detached(&f, NewRun::default()).unwrap();
    let file = h.run_detached(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    let last = file.transitions.last().unwrap();
    assert_eq!(last.reason, Some(Reason::LockUnavailable));
    assert_eq!(
        last.summary.as_deref(),
        Some("lock `build` is held by another run")
    );
}

#[test]
fn a_child_waits_for_whoever_is_looking_at_its_lock() {
    let mut h = Harness::new();
    let f = flow(json!({}), json!([{"name": "one", "run": "true"}]));
    h.prepare_detached(&f, NewRun::default()).unwrap();
    // `flow status` takes a shared lock to see whether there is a runner.
    let probe = File::open(h.context.layout.run_lock()).unwrap();
    probe.lock_shared().unwrap();
    let status = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(probe);
    });
    let file = h.try_run_detached(&f).unwrap();
    status.join().unwrap();
    assert_eq!(file.state, RunState::Completed);
}
