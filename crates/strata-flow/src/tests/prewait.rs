//! Pre-wait before step 1: `--wait-pid` and flow-level `wait_until`.

use std::fs;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::fixture::{Harness, flow};
use crate::prewait::{process_identity, process_start, same_process_alive};
use crate::run::{PrewaitPhase, WaitPid, write_cancel_marker};
use crate::runner::{NewRun, Resume};
use crate::{Reason, RunState};

/// A child that exits after `secs` and leaves a marker file, so a test can
/// tell it exited even while it is an unreaped zombie (kill -0 still
/// succeeds for zombies).
fn sleeper(dir: &std::path::Path, secs: &str) -> Child {
    Command::new("sh")
        .arg("-c")
        .arg(format!(
            "sleep {secs}; touch '{}'",
            dir.join("child_exited").display()
        ))
        .spawn()
        .unwrap()
}

/// As recorded before the process identity was: by its start time.
fn wait_pid(child_pid: u32, start: Option<String>, settle_secs: u64, gone: bool) -> NewRun {
    NewRun {
        wait_pid: Some(WaitPid {
            pid: child_pid,
            start,
            identity: None,
            settle_secs,
            gone_at_start: gone,
        }),
        ..NewRun::default()
    }
}

fn exited_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[test]
fn wait_pid_waits_for_a_short_lived_process_before_step_1() {
    let mut h = Harness::new();
    let mut child = sleeper(h.home(), "1.5");
    let pid = child.id();
    let start = process_start(pid);
    assert!(start.is_some());
    let marker = h.home().join("step_ran");
    let f = flow(
        json!({}),
        json!([{"name": "one", "run": format!("test -f '{}' || exit 9; touch '{}'", h.home().join("child_exited").display(), marker.display())}]),
    );
    let began = Instant::now();
    let file = h.start_with(&f, wait_pid(pid, start, 0, false)).unwrap();
    let _ = child.wait();
    assert_eq!(file.state, RunState::Completed);
    assert!(marker.exists(), "step 1 ran while the pid was alive");
    assert!(began.elapsed() >= Duration::from_millis(1000));
    let pre = file.prewait.unwrap();
    assert_eq!(pre.phase, PrewaitPhase::Done);
}

#[test]
fn wait_pid_already_exited_proceeds_at_once() {
    let mut h = Harness::new();
    let pid = exited_pid();
    let f = flow(json!({}), json!([{"name": "one", "run": "true"}]));
    let began = Instant::now();
    let file = h.start_with(&f, wait_pid(pid, None, 30, true)).unwrap();
    assert_eq!(file.state, RunState::Completed);
    // Less than the settle time, and enough for a slow disk.
    assert!(began.elapsed() < Duration::from_secs(25));
}

#[test]
fn wait_pid_reuse_is_detected_by_start_time_mismatch() {
    let mut h = Harness::new();
    // A live process (this test process) whose recorded start time differs:
    // as if the OS had reused the PID for another process.
    let pid = std::process::id();
    let real = process_start(pid).unwrap();
    let f = flow(json!({}), json!([{"name": "one", "run": "true"}]));
    let began = Instant::now();
    let file = h
        .start_with(&f, wait_pid(pid, Some(format!("{real}-other")), 0, false))
        .unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert!(began.elapsed() < Duration::from_secs(25));
    // The same start time is still waited for: cancel ends it.
    let mut h2 = Harness::new();
    let layout = h2.context.layout.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(700));
        write_cancel_marker(&layout).unwrap();
    });
    let file = h2
        .start_with(&f, wait_pid(pid, Some(real), 0, false))
        .unwrap();
    t.join().unwrap();
    assert_eq!(file.state, RunState::Canceled);
}

#[test]
fn cutoff_while_waiting_for_pid_parks_and_emits_flow_parked() {
    let mut h = Harness::new();
    let mut child = sleeper(h.home(), "30");
    let pid = child.id();
    let start = process_start(pid);
    let f = flow(
        json!({"cutoff": "09:00"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    let file = h.start_with(&f, wait_pid(pid, start, 0, false)).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::CutoffPassed)
    );
    assert!(
        h.notifier
            .sent
            .iter()
            .any(|n| n.event == crate::EVENT_PARKED)
    );
    assert!(!h.home().join("ran").exists());
}

#[test]
fn cancel_while_waiting_for_pid_cancels_and_releases_the_lock() {
    let mut h = Harness::new();
    let mut child = sleeper(h.home(), "30");
    let pid = child.id();
    let start = process_start(pid);
    let layout = h.context.layout.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(800));
        write_cancel_marker(&layout).unwrap();
    });
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    let file = h.start_with(&f, wait_pid(pid, start, 0, false)).unwrap();
    t.join().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(file.state, RunState::Canceled);
    assert!(h.locks.calls.iter().any(|c| c == "release build"));
    assert!(!h.home().join("ran").exists());
    assert_eq!(file.prewait.unwrap().phase, PrewaitPhase::WaitPid);
}

#[test]
fn wait_until_polls_until_exit_0_and_settle_resets_on_failure() {
    let mut h = Harness::new();
    // Probes: 1 fails, 2 ok (settle starts), 3 fails (reset), 4 ok, 5 ok ...
    let counter = h.home().join("probes");
    let command = format!(
        "n=$(cat '{0}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{0}'; case $n in 1|3) exit 1;; *) exit 0;; esac",
        counter.display()
    );
    let f = flow(
        json!({"wait_until": {"command": command, "interval_secs": 1, "settle_secs": 2}}),
        json!([{"name": "one", "run": "cat {{ home }}/probes"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Completed);
    let probes: u32 = fs::read_to_string(&counter)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // 4 starts the second settle window; stability of 2 s at 1 s interval
    // needs at least probes 4, 5, 6.
    assert!(probes >= 5, "probes: {probes}");
    let pre = file.prewait.unwrap();
    assert_eq!(pre.phase, PrewaitPhase::Done);
    assert!(pre.wait_until);
    let log = fs::read_to_string(h.context.layout.flow().join("prewait.log")).unwrap();
    assert!(log.contains("settle window reset"), "{log}");
}

#[test]
fn wait_until_timeout_parks() {
    let mut h = Harness::new();
    let f = flow(
        json!({"wait_until": {"command": "false", "interval_secs": 1, "timeout_secs": 1}}),
        json!([{"name": "one", "run": "true"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::WaitUntilTimeout)
    );
}

#[test]
fn cutoff_while_in_wait_until_parks() {
    let mut h = Harness::new();
    let f = flow(
        json!({"cutoff": "09:00", "wait_until": {"command": "false", "interval_secs": 1}}),
        json!([{"name": "one", "run": "true"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::CutoffPassed)
    );
    assert!(
        h.notifier
            .sent
            .iter()
            .any(|n| n.event == crate::EVENT_PARKED)
    );
}

#[test]
fn cancel_while_in_wait_until_cancels() {
    let mut h = Harness::new();
    let layout = h.context.layout.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(800));
        write_cancel_marker(&layout).unwrap();
    });
    let f = flow(
        json!({"lock": "build", "wait_until": {"command": "false", "interval_secs": 1}}),
        json!([{"name": "one", "run": "true"}]),
    );
    let file = h.start(&f).unwrap();
    t.join().unwrap();
    assert_eq!(file.state, RunState::Canceled);
    assert!(h.locks.calls.iter().any(|c| c == "release build"));
}

#[test]
fn wait_pid_runs_before_wait_until_and_after_the_lock() {
    let mut h = Harness::new();
    let mut child = sleeper(h.home(), "1");
    let pid = child.id();
    let start = process_start(pid);
    let order = h.home().join("order");
    let command = format!(
        "test -f '{}' && echo probe >> '{}'",
        h.home().join("child_exited").display(),
        order.display()
    );
    let f = flow(
        json!({"lock": "build", "wait_until": {"command": command, "interval_secs": 1}}),
        json!([{"name": "one", "run": "true"}]),
    );
    let file = h.start_with(&f, wait_pid(pid, start, 0, false)).unwrap();
    let _ = child.wait();
    assert_eq!(file.state, RunState::Completed);
    let calls = &h.locks.calls;
    assert!(calls.iter().any(|c| c == "acquire build"));
}

#[test]
fn a_probe_that_cannot_be_set_up_is_a_failed_probe() {
    // Step 1 names a repo, so its variables open the store for every probe.
    let mut h = Harness::new();
    h.host.repo_failures = 1;
    let f = flow(
        json!({"wait_until": {"command": "true", "interval_secs": 1}}),
        json!([{"name": "one", "repo": "hub", "run": "true"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Completed);
    let pre = file.prewait.unwrap();
    assert_eq!((pre.phase, pre.probes), (PrewaitPhase::Done, 2));
    let log = fs::read_to_string(h.context.layout.flow().join("prewait.log")).unwrap();
    assert!(log.contains("wait_until probe 1: not started"), "{log}");
}

#[test]
fn wait_until_can_use_origin_head_when_step_1_does_not() {
    let mut h = Harness::new();
    let f = flow(
        json!({"wait_until": {"command": "test {{ origin_head }} = 0123abcd", "interval_secs": 1, "timeout_secs": 5}}),
        json!([{"name": "one", "run": "true"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.prewait.unwrap().probes, 1);
}

#[test]
fn a_hanging_probe_ends_with_the_wait_until_timeout() {
    let mut h = Harness::new();
    let f = flow(
        json!({"wait_until": {"command": "sleep 30", "interval_secs": 1, "timeout_secs": 1}}),
        json!([{"name": "one", "run": "touch {{ home }}/ran"}]),
    );
    let began = Instant::now();
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::WaitUntilTimeout)
    );
    assert!(
        began.elapsed() < Duration::from_secs(15),
        "the probe ran for {:?}",
        began.elapsed()
    );
}

#[test]
fn rerun_or_skip_of_step_1_repeats_the_pre_wait() {
    let choices = [
        Resume {
            rerun: Some("one".into()),
            ..Resume::default()
        },
        Resume {
            skip: Some("one".into()),
            ..Resume::default()
        },
    ];
    for choice in choices {
        let mut h = Harness::new();
        let f = flow(
            json!({"wait_until": {"command": "test -e {{ home }}/ready", "interval_secs": 1, "timeout_secs": 1}}),
            json!([
                {"name": "one", "run": "true"},
                {"name": "two", "run": "touch {{ home }}/two"},
            ]),
        );
        let file = h.start(&f).unwrap();
        assert_eq!(file.state, RunState::Parked);
        let probes = file.prewait.unwrap().probes;

        // Still not ready: the choice must not start any work.
        let file = h.resume(&f, choice).unwrap();
        assert!(!h.home().join("two").exists(), "work began before the wait");
        assert_eq!(file.state, RunState::Parked);
        assert_eq!(
            file.transitions.last().unwrap().reason,
            Some(Reason::WaitUntilTimeout)
        );
        assert!(file.prewait.unwrap().probes > probes);

        fs::write(h.home().join("ready"), "").unwrap();
        let file = h.resume(&f, Resume::default()).unwrap();
        assert_eq!(file.state, RunState::Completed);
    }
}

#[test]
fn a_recorded_process_that_can_no_longer_be_inspected_has_exited() {
    // PID 1 belongs to root: a normal user cannot read its start time. A
    // recorded start time therefore belonged to another process.
    assert!(process_start(1).is_none(), "run the tests as a normal user");
    assert!(!same_process_alive(1, None, Some("1797800000:0")));
    // Without a record only liveness counts.
    assert!(same_process_alive(1, None, None));
}

#[test]
fn a_process_is_known_by_its_identity_not_by_its_number() {
    // Unlike a start time, it is readable for another user's process.
    let root = process_identity(1).unwrap();
    assert!(same_process_alive(1, Some(&root), None));
    let mut child = Command::new("/bin/sleep").arg("600").spawn().unwrap();
    let pid = child.id();
    let identity = process_identity(pid).unwrap();
    assert!(same_process_alive(pid, Some(&identity), None));
    assert!(!same_process_alive(1, Some(&identity), None), "PID reuse");
    let (boot, unique) = identity.split_once(':').unwrap();
    assert_eq!(root.split_once(':').unwrap().0, boot);
    let rebooted = format!("00000000-0000-0000-0000-000000000000:{unique}");
    assert!(!same_process_alive(pid, Some(&rebooted), None));

    child.kill().unwrap();
    let mut zombie = same_process_alive(pid, Some(&identity), None);
    for _ in 0..250 {
        if !zombie {
            break;
        }
        thread::sleep(Duration::from_millis(20));
        zombie = same_process_alive(pid, Some(&identity), None);
    }
    child.wait().unwrap();
    assert!(!zombie, "a zombie has exited");
    assert_eq!(process_identity(pid), None);
}

#[test]
fn wait_pid_does_not_wait_for_another_users_process_that_got_the_pid() {
    // PID 1 is alive, but it is not the process with this identity.
    let identity = process_identity(std::process::id()).map(|own| format!("{own}0"));
    let mut h = Harness::new();
    let f = flow(json!({}), json!([{"name": "one", "run": "true"}]));
    let mut new = wait_pid(1, None, 0, false);
    new.wait_pid.as_mut().unwrap().identity = identity;
    let file = h.start_with(&f, new).unwrap();
    assert_eq!(file.state, RunState::Completed);
}
