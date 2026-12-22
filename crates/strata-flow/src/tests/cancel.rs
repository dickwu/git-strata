//! `flow cancel`: a live runner that finds the marker, and a run without a
//! runner (`cancel_offline`).

use std::process::Child;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::{fs, io, thread};

use serde_json::{Value, json};
use strata_handoff::StepStatus;
use strata_types::Code;

use super::fixture::{Harness, away, flow, leftover_step, scripted};
use crate::run::{Phase, RunFile, RunLock, RunStore, write_cancel_marker};
use crate::runner::{NewRun, Resume};
use crate::{Flow, Reason, RunState};

/// Kills a process group a test left behind, also when it fails.
struct Leftover(i32);

impl Leftover {
    fn running(&self) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::killpg(self.0, 0) == 0 }
    }

    /// As the runner sees it: also while members are dead but not reaped yet,
    /// which is what `EPERM` means here.
    fn alive(&self) -> bool {
        self.running() || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

impl Drop for Leftover {
    fn drop(&mut self) {
        if self.alive() {
            // SAFETY: a group this test started, alive a moment ago.
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }
}

/// SIGTERM for the runner once `started` exists; for `flow cancel`, the marker
/// first.
fn stop_when_started(h: &Harness, cancel: bool) -> thread::JoinHandle<()> {
    let started = h.home().join("started");
    let layout = h.context.layout.clone();
    let interrupt = h.interrupt.clone();
    thread::spawn(move || {
        for _ in 0..500 {
            if started.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if cancel {
            write_cancel_marker(&layout).unwrap();
        }
        interrupt.store(true, Ordering::SeqCst);
    })
}

fn reason_of(e: &strata_types::StrataError) -> Value {
    e.detail.as_ref().unwrap()["reason"].clone()
}

#[test]
fn cancel_kills_a_step_that_ignores_sigterm() {
    let mut h = Harness::new();
    h.script(
        "stubborn",
        "trap '' TERM\ntouch \"$(dirname \"$0\")/started\"\nsleep 30\n",
    );
    let f = flow(
        json!({"lock": "build"}),
        json!([scripted("stubborn", json!({}))]),
    );
    let canceler = stop_when_started(&h, true);
    let file = h.start(&f).unwrap();
    canceler.join().unwrap();
    let group = Leftover(file.cursor.pgid.unwrap());
    assert_eq!(file.state, RunState::Canceled);
    assert!(!group.alive(), "the lock was released beside a live step");
    assert_eq!(h.locks.calls.last().unwrap(), "release build");
}

#[test]
fn cancel_records_how_the_interrupted_step_ended() {
    let mut h = Harness::new();
    h.script(
        "slow",
        "trap 'exit 7' TERM\ntouch \"$(dirname \"$0\")/started\"\nwhile :; do sleep 0.1; done\n",
    );
    let f = flow(json!({}), json!([scripted("slow", json!({}))]));
    let canceler = stop_when_started(&h, true);
    let file = h.start(&f).unwrap();
    canceler.join().unwrap();
    assert_eq!(file.state, RunState::Canceled);
    let step = &file.steps[0];
    assert_eq!(step.exit, Some(7));
    assert_eq!(step.reason.as_deref(), Some("interrupted"));
    assert_eq!(step.status, StepStatus::Failed, "it will not run again");
}

#[test]
fn a_cancel_that_comes_after_the_grace_period_keeps_the_lock() {
    let mut h = Harness::new();
    h.script(
        "stubborn",
        "trap '' TERM\ntouch \"$(dirname \"$0\")/started\"\nsleep 30\n",
    );
    let f = flow(
        json!({"lock": "build"}),
        json!([scripted("stubborn", json!({"lock": "port"}))]),
    );
    // An interrupt leaves the step running. Its step lock is released right
    // after that, and `flow cancel` comes only then.
    let layout = h.context.layout.clone();
    h.locks.on_release = Some(Box::new(move |name| {
        if name == "port" {
            write_cancel_marker(&layout).unwrap();
        }
    }));
    let interrupter = stop_when_started(&h, false);
    let file = h.start(&f).unwrap();
    interrupter.join().unwrap();
    let pgid = file.cursor.pgid.unwrap();
    let group = Leftover(pgid);
    assert!(group.running());
    assert_eq!(file.state, RunState::Parked);
    let calls = h.locks.calls.clone();
    assert!(calls.last().unwrap().starts_with("suspend build"));
    assert!(!calls.iter().any(|c| c == "release build"), "{calls:?}");

    // The runner is gone, so the CLI takes the offline way.
    let e = h.cancel_offline(&f).unwrap_err();
    assert_eq!(reason_of(&e), "flow_step_still_running");
    drop(group);
    // SAFETY: reaping the shell this test started; its Child was dropped.
    assert_eq!(
        unsafe { libc::waitpid(pgid, std::ptr::null_mut(), 0) },
        pgid
    );
    while Leftover(pgid).alive() {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(h.cancel_offline(&f).unwrap().state, RunState::Canceled);
    assert_eq!(h.locks.calls.last().unwrap(), "release build");
}

/// A stopped run whose step 1 was interrupted while its group stayed alive.
fn parked_beside(h: &mut Harness, f: &Flow) -> (RunFile, Child) {
    let child = leftover_step();
    let pgid = child.id() as i32;
    h.interrupt.store(true, Ordering::SeqCst);
    h.start(f).unwrap();
    h.interrupt.store(false, Ordering::SeqCst);
    let layout = h.context.layout.clone();
    let file = super::fixture::retry_busy(|| {
        let lock = RunLock::acquire(&layout)?;
        let mut store = RunStore::open(&layout, &lock)?;
        store.update(&h.clock, |file| {
            file.cursor.phase = Phase::Running;
            file.cursor.pgid = Some(pgid);
        })?;
        Ok(store.file().clone())
    })
    .unwrap();
    (file, child)
}

#[test]
fn an_offline_cancel_waits_for_the_step_that_is_still_alive() {
    let mut h = Harness::new();
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "true"}]),
    );
    let (before, mut child) = parked_beside(&mut h, &f);
    let calls = h.locks.calls.len();
    let e = h.cancel_offline(&f).unwrap_err();
    assert_eq!(e.code, Code::Busy);
    assert_eq!(reason_of(&e), "flow_step_still_running");
    assert_eq!(e.detail.unwrap()["pgid"], child.id());
    assert_eq!(h.disk()["state"], "parked");
    assert_eq!(h.disk()["seq"], before.seq, "nothing was written");
    assert_eq!(h.locks.calls.len(), calls, "the lock was not touched");
    // Its number is only known from a file, so it is never signalled.
    assert!(child.try_wait().unwrap().is_none(), "the group was killed");

    child.kill().unwrap();
    child.wait().unwrap();
    let file = h.cancel_offline(&f).unwrap();
    assert_eq!(file.state, RunState::Canceled);
}

#[test]
fn a_step_from_before_a_reboot_is_gone_whatever_has_its_number_now() {
    for cancel in [true, false] {
        let mut h = Harness::new();
        let f = flow(
            json!({}),
            json!([{"name": "one", "run": "true", "idempotent": true}]),
        );
        let (_, mut child) = parked_beside(&mut h, &f);
        fs::write(
            h.context.layout.run_lock(),
            "4711\n00000000-0000-0000-0000-000000000000:12\n",
        )
        .unwrap();
        let file = if cancel {
            h.cancel_offline(&f)
        } else {
            h.resume(&f, Resume::default())
        };
        let ended = child.try_wait().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let expected = if cancel {
            RunState::Canceled
        } else {
            RunState::Completed
        };
        assert_eq!(file.unwrap().state, expected);
        assert!(ended.is_none(), "an unrelated process was killed");
    }
}

#[test]
fn a_failed_release_leaves_the_run_and_its_lock_for_another_cancel() {
    let mut h = Harness::new();
    h.script("flaky", "exit 1");
    let f = flow(
        json!({"lock": "build"}),
        json!([scripted("flaky", json!({"error_policy": "park"}))]),
    );
    assert_eq!(h.start(&f).unwrap().state, RunState::Parked);
    let before = fs::read(h.context.layout.run_json()).unwrap();

    h.locks.release_errors = [away("daemon_down")].into();
    let e = h.cancel_offline(&f).unwrap_err();
    assert_eq!(reason_of(&e), "daemon_down");
    assert_eq!(
        fs::read(h.context.layout.run_json()).unwrap(),
        before,
        "the lock would be lost for hours without its lease ID"
    );

    let file = h.cancel_offline(&f).unwrap();
    assert_eq!(file.state, RunState::Canceled);
    assert!(file.locks.is_empty());
    assert_eq!(h.locks.calls.last().unwrap(), "release build");
}

#[test]
fn a_lock_that_is_no_longer_ours_does_not_block_an_offline_cancel() {
    let mut h = Harness::new();
    h.script("flaky", "exit 1");
    let f = flow(
        json!({"lock": "build"}),
        json!([scripted("flaky", json!({"error_policy": "park"}))]),
    );
    h.start(&f).unwrap();
    h.locks.release_errors = [away("flow_lock_lost"), away("flow_lock_lost")].into();
    assert_eq!(h.cancel_offline(&f).unwrap().state, RunState::Canceled);
}

#[test]
fn an_offline_cancel_ends_queued_and_waiting_runs_and_refuses_finished_ones() {
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    let mut h = Harness::new();
    let queue = NewRun {
        queue: true,
        ..NewRun::default()
    };
    h.prepare_detached(&f, queue).unwrap();
    let file = h.cancel_offline(&f).unwrap();
    assert_eq!(file.state, RunState::Canceled);
    let last = file.transitions.last().unwrap();
    assert_eq!((last.reason, &last.event), (Some(Reason::Canceled), &None));
    assert!(!h.home().join("ran").exists());

    for refused in [h.cancel_offline(&f), h.resume(&f, Resume::default())] {
        let e = refused.unwrap_err();
        assert_eq!(
            (e.code, reason_of(&e)),
            (Code::InvalidInput, json!("flow_finished"))
        );
    }
}
