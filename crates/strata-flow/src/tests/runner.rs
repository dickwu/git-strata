//! The engine end to end (§1.4, §4.6–§4.12), with short `sh` steps, a fake
//! clock, fake locks and a notifier that checks write-before-send.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use strata_handoff::{HandoffFile, StepInput};
use strata_types::{Code, SessionId};

use crate::Reason;
use crate::RunState;
use crate::cutoff::LocalDate;
use crate::run::{Phase, RunLock, RunStore, new_run_file};
use crate::runner::{NewRun, Resume};
use crate::tests::fixture::{Harness, envelope, flow, scripted};

fn events(h: &Harness) -> Vec<(String, Option<String>)> {
    h.notifier.events()
}

fn ev(event: &str, reason: Option<&str>) -> (String, Option<String>) {
    (event.to_owned(), reason.map(str::to_owned))
}

fn rerun(step: &str) -> Resume {
    Resume {
        rerun: Some(step.into()),
        ..Resume::default()
    }
}

fn skip(step: &str) -> Resume {
    Resume {
        skip: Some(step.into()),
        ..Resume::default()
    }
}

fn reason_of(e: &strata_types::StrataError) -> Value {
    e.detail.as_ref().unwrap()["reason"].clone()
}

#[test]
fn steps_run_in_order_capture_values_and_complete() {
    let mut h = Harness::new();
    h.host.env.insert("SOURCE".into(), "hunter2-secret".into());
    let f = flow(
        json!({"env": {"TOKEN": "$SOURCE", "PLAIN": "x"}, "vars": {"channel": "beta"}}),
        json!([
            {"name": "version", "run": "echo '  v1.2.3  '", "capture": "ver"},
            {"name": "never", "run": "exit 1", "when": "channel == \"stable\""},
            {"name": "skipped", "run": "exit 1"},
            {"name": "build", "milestone": true,
             "run": "printf '%s|%s|%s|%s' \"$STRATA_FLOW_RUN_ID\" \"$STRATA_FLOW_STEP\" \"$TOKEN\" {{ ver }} > seen",
             "capture_after": [{"name": "size", "run": "wc -c < seen | tr -d ' '"}]},
            {"name": "after", "run": "echo {{ size }} > \"$STRATA_STEP_DIR/size\""},
        ]),
    );
    let new = NewRun {
        skip: BTreeSet::from(["skipped".to_owned()]),
        ..NewRun::default()
    };
    let file = h.start_with(&f, new).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.vars["ver"], "v1.2.3");
    let seen = fs::read_to_string(h.step_dir(4, "build").join("seen")).unwrap();
    assert_eq!(seen, "r-abcdefgh23|build|hunter2-secret|v1.2.3");
    assert_eq!(file.vars["size"], seen.len().to_string());
    let statuses: Vec<_> = file
        .steps
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                serde_json::to_value(s.status).unwrap(),
                s.reason.clone(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        vec![
            ("version", json!("ok"), None),
            ("never", json!("skipped"), Some("when_false".into())),
            ("skipped", json!("skipped"), Some("skip_option".into())),
            ("build", json!("ok"), None),
            ("after", json!("ok"), None),
        ]
    );
    assert_eq!(
        events(&h),
        vec![ev("step.completed", None), ev("flow.completed", None)]
    );
    assert_eq!(h.notifier.sent[0].step.as_deref(), Some("04-build"));
    assert_eq!(h.notifier.sent[0].event_id, "r-abcdefgh23.2");
    assert_eq!(h.notifier.sent[1].event_id, "r-abcdefgh23.3");
    let disk = h.disk();
    assert_eq!(disk["state"], "completed");
    assert!(
        disk["transitions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["notify"] != "pending")
    );

    // input.json carries identifying values only, never flow variables or
    // environment values.
    let input = StepInput::read(&h.step_dir(4, "build").join("input.json")).unwrap();
    assert_eq!(input.vars["run_id"], "r-abcdefgh23");
    assert_eq!(input.vars["step_name"], "build");
    assert!(!input.vars.contains_key("channel") && !input.vars.contains_key("ver"));
    let input_text = fs::read_to_string(h.step_dir(4, "build").join("input.json")).unwrap();
    assert!(!input_text.contains("hunter2"));
    // Nor do the events or run.json's transitions.
    assert!(!format!("{:?}", h.notifier.sent).contains("hunter2"));
    assert!(!disk["transitions"].to_string().contains("hunter2"));
}

#[test]
fn abort_runs_on_error_then_fails() {
    let mut h = Harness::new();
    h.script("fail", "echo out; exit 3");
    let f = flow(
        json!({}),
        json!([
            scripted("fail", json!({"on_error": "touch {{ home }}/cleaned"})),
            {"name": "never", "run": "touch {{ home }}/never"},
        ]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert!(h.home().join("cleaned").exists());
    assert!(!h.home().join("never").exists());
    assert_eq!(events(&h), vec![ev("flow.failed", Some("step_failed"))]);
    let sent = &h.notifier.sent[0];
    assert_eq!(sent.step.as_deref(), Some("01-fail"));
    let diagnostic = sent.diagnostics.as_ref().unwrap();
    assert_eq!(diagnostic.exit_code, Some(3));
    assert_eq!(diagnostic.step_reason.as_deref(), Some("exit_status"));
    assert!(diagnostic.error.is_none() && diagnostic.signal.is_none());
    assert_eq!(
        sent.summary.as_deref(),
        Some("step 01-fail failed: exit_status")
    );
    assert_eq!(file.steps[0].exit, Some(3));
    assert_eq!(file.steps[0].reason.as_deref(), Some("exit_status"));
    let log = fs::read_to_string(h.step_dir(1, "fail").join("run.log")).unwrap();
    assert!(
        log.contains("fail attempt 1") && log.contains("fail on_error"),
        "{log}"
    );
    // A finished run cannot be resumed.
    let e = h.resume(&f, Resume::default()).unwrap_err();
    assert_eq!(reason_of(&e), "flow_finished");
}

#[test]
fn retries_double_their_delay_then_follow_retry_then() {
    let mut h = Harness::new();
    // Fails twice, then succeeds.
    h.script(
        "flaky",
        "n=$(cat count 2>/dev/null || echo 0); echo $((n+1)) > count; [ \"$n\" -ge 2 ]",
    );
    h.script("hopeless", "exit 1");
    let f = flow(
        json!({"defaults": {"error_policy": "retry", "max_retries": 2, "retry_delay_secs": 10}}),
        json!([
            scripted("flaky", json!({})),
            scripted(
                "hopeless",
                json!({"max_retries": 1, "retry_then": "park", "retry_delay_secs": 7})
            ),
        ]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.steps[0].attempts, 3);
    assert_eq!(file.steps[0].status, strata_handoff::StepStatus::Ok);
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.steps[1].attempts, 2);
    // 10 + 20 for flaky, 7 for hopeless.
    assert_eq!(h.clock.slept(), Duration::from_secs(37));
    assert_eq!(events(&h), vec![ev("flow.parked", Some("step_failed"))]);
    // The step directory is kept across attempts.
    let dir = h.step_dir(1, "flaky");
    assert_eq!(fs::read_to_string(dir.join("count")).unwrap().trim(), "3");

    // `park`: resuming runs the step again.
    h.script("hopeless", "exit 0");
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[1].attempts, 3);
}

#[test]
fn not_tty_waits_for_a_human_and_a_rerun_is_not_announced_twice() {
    let mut h = Harness::new();
    let refusal = envelope("NotTty", Some("not_tty"), Some("publish"));
    h.script(
        "publish",
        &format!("echo 'progress'\necho '{refusal}'\nexit 1\n"),
    );
    let f = flow(
        json!({"lock": "release", "lock_hold_secs": 600}),
        json!([scripted(
            "publish",
            json!({"error_policy": "retry", "max_retries": 3})
        )]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.steps[0].attempts, 1, "a gate is never retried");
    assert_eq!(file.cursor.phase, Phase::Gate);
    assert_eq!(events(&h), vec![ev("flow.waiting_human", Some("not_tty"))]);
    let sent = h.notifier.sent[0].clone();
    assert_eq!(sent.gate.as_deref(), Some("publish"));
    let step_dir = h.step_dir(1, "publish");
    let command = sent.command.unwrap();
    assert_eq!(
        command,
        format!(
            "cd '{}' && sh {}/publish.sh",
            step_dir.display(),
            h.home().display()
        )
    );
    let wait = file.wait.as_ref().unwrap();
    assert_eq!(wait.reason, Reason::NotTty);
    assert_eq!(wait.commands, vec![command]);
    // The flow lock is held across the wait, suspended.
    assert_eq!(
        h.locks.calls,
        vec!["acquire release", "suspend release 600"]
    );
    assert_eq!(
        serde_json::to_value(&file.locks).unwrap()[0]["state"],
        "suspended"
    );

    // Still refused after resuming: waiting again, no second event.
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.steps[0].attempts, 2);
    assert_eq!(h.notifier.sent.len(), 1);
    let last = file.transitions.last().unwrap();
    assert_eq!(
        (last.reason, last.event.as_ref()),
        (Some(Reason::NotTty), None)
    );

    // The human published: the rerun gets NoCommit, which completes it.
    let done = envelope("NoCommit", Some("nothing_to_publish"), None);
    h.script("publish", &format!("echo '{done}'\nexit 1\n"));
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("no_commit"));
    assert_eq!(
        events(&h),
        vec![
            ev("flow.waiting_human", Some("not_tty")),
            ev("flow.completed", None)
        ]
    );
    assert_eq!(
        h.locks.calls[2..],
        [
            "acquire release",
            "suspend release 600",
            "acquire release",
            "release release"
        ]
    );
    assert!(file.locks.is_empty());
}

#[test]
fn plan_changed_reruns_once_then_needs_a_human() {
    let mut h = Harness::new();
    let changed = envelope("NotConfirmed", Some("plan_changed"), Some("publish"));
    h.script(
        "publish",
        &format!(
            "n=$(cat {home}/count 2>/dev/null || echo 0); echo $((n+1)) > {home}/count\n\
             [ \"$n\" -ge 1 ] && exit 0\necho '{changed}'; exit 1\n",
            home = h.home().display()
        ),
    );
    let f = flow(json!({}), json!([scripted("publish", json!({}))]));
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].attempts, 2);
    assert!(h.notifier.sent.iter().all(|s| s.event == "flow.completed"));

    let mut h = Harness::new();
    h.script("publish", &format!("echo '{changed}'; exit 1\n"));
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.steps[0].attempts, 2);
    assert_eq!(
        events(&h),
        vec![ev("flow.waiting_human", Some("not_confirmed"))]
    );
    assert!(
        h.notifier.sent[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("plan_changed")
    );
}

#[test]
fn unknown_outcomes_wait_and_need_an_explicit_choice() {
    let mut h = Harness::new();
    let unknown = envelope("Unknown", Some("push_timeout"), Some("push"));
    h.script("push", &format!("echo '{unknown}'; exit 1\n"));
    let f = flow(
        json!({}),
        json!([
            scripted("push", json!({"error_policy": "retry", "max_retries": 2})),
            {"name": "next", "run": "true"},
        ]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.steps[0].attempts, 1, "Unknown is never retried");
    assert_eq!(
        events(&h),
        vec![ev("flow.waiting_human", Some("outcome_unknown"))]
    );
    let sent = &h.notifier.sent[0];
    assert_eq!(sent.gate.as_deref(), Some("inspect"));
    assert_eq!(sent.command.as_deref(), Some("git-strata status"));

    let e = h.resume(&f, Resume::default()).unwrap_err();
    assert_eq!(reason_of(&e), "flow_resume_choice");
    let e = h.resume(&f, skip("next")).unwrap_err();
    assert_eq!(reason_of(&e), "flow_resume_step");
    let both = Resume {
        rerun: Some("push".into()),
        abort: true,
        ..Resume::default()
    };
    assert_eq!(
        reason_of(&h.resume(&f, both).unwrap_err()),
        "flow_resume_choice"
    );
    assert_eq!(h.disk()["state"], "waiting_human");

    let file = h.resume(&f, skip("push")).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("skip_on_resume"));
    assert_eq!(
        serde_json::to_value(file.steps[0].status).unwrap(),
        "skipped"
    );
}

#[test]
fn corrupt_fails_at_once_whatever_the_policy() {
    let mut h = Harness::new();
    let corrupt = envelope("Corrupt", Some("store"), None);
    h.script("bad", &format!("echo '{corrupt}'; exit 1\n"));
    let f = flow(
        json!({}),
        json!([scripted(
            "bad",
            json!({"error_policy": "retry", "max_retries": 3, "on_error": "touch {{ home }}/cleaned"})
        )]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(file.steps[0].attempts, 1);
    assert_eq!(h.clock.slept(), Duration::ZERO);
    assert_eq!(events(&h), vec![ev("flow.failed", Some("corrupt_state"))]);
    let error = file.steps[0].error.as_ref().unwrap();
    assert_eq!(
        (error.code.as_str(), error.reason.as_deref()),
        ("Corrupt", Some("store"))
    );
}

#[test]
fn a_git_strata_step_without_an_envelope_fails() {
    let mut h = Harness::new();
    // strata_bin is /usr/bin/true here: exit 0, no output.
    h.context.strata_bin = "/usr/bin/true".into();
    let f = flow(
        json!({}),
        json!([{"name": "publish", "command": "git-strata", "args": ["publish", "--from", "{{ run_id }}"]}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("envelope_missing"));
}

#[test]
fn verdicts_fail_or_block_a_step_that_exited_zero() {
    let verdict = |status: &str| {
        format!(
            "printf '{{\"schema_version\":1,\"run_id\":\"%s\",\"kind\":\"step\",\"step\":{{\"index\":1,\"name\":\"review\"}},\
             \"status\":\"{status}\",\"summary\":\"s\",\"output\":\"output.md\",\"artifacts\":[],\"next\":null,\
             \"created\":\"2026-12-18T10:00:00Z\"}}' \"$STRATA_FLOW_RUN_ID\" > \"$STRATA_STEP_DIR/verdict.json\"\n"
        )
    };
    let f = flow(json!({}), json!([scripted("review", json!({}))]));

    let mut h = Harness::new();
    h.script("review", &verdict("blocked"));
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(
        events(&h),
        vec![ev("flow.waiting_human", Some("step_blocked"))]
    );
    assert_eq!(
        file.transitions.last().unwrap().verdict,
        Some(h.step_dir(1, "review").join("verdict.json"))
    );
    assert!(file.verdict.as_deref().unwrap().contains("\"blocked\""));
    // The rerun after the human moves the old verdict aside.
    h.script("review", &verdict("ok"));
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert!(h.step_dir(1, "review").join("verdict.a1.json").exists());
    assert!(file.verdict.as_deref().unwrap().contains("\"ok\""));

    let mut h = Harness::new();
    h.script("review", &verdict("failed"));
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("verdict_failed"));
}

#[test]
fn verify_and_assume_done_after_a_human() {
    let refusal = envelope("NotTty", Some("not_tty"), Some("push"));
    let f = flow(
        json!({}),
        json!([
            scripted(
                "push",
                json!({"after_human": "verify", "verify": "test -e {{ home }}/pushed", "milestone": true})
            ),
            scripted("approve", json!({"after_human": "assume_done"})),
        ]),
    );
    let mut h = Harness::new();
    h.script("push", &format!("echo '{refusal}'; exit 1\n"));
    h.script("approve", &format!("echo '{refusal}'; exit 1\n"));
    assert_eq!(h.start(&f).unwrap().state, RunState::WaitingHuman);
    // Not pushed yet: still waiting, quietly.
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.wait.as_ref().unwrap().gate.as_deref(), Some("push"));
    assert_eq!(h.notifier.sent.len(), 1);
    fs::write(h.home().join("pushed"), "").unwrap();
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.steps[0].reason.as_deref(), Some("verified"));
    assert_eq!(file.steps[0].attempts, 1, "verify does not rerun the step");
    assert_eq!(file.state, RunState::WaitingHuman);
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[1].reason.as_deref(), Some("assumed_done"));
    assert_eq!(
        events(&h),
        vec![
            ev("flow.waiting_human", Some("not_tty")),
            ev("step.completed", None),
            ev("flow.waiting_human", Some("not_tty")),
            ev("flow.completed", None),
        ]
    );
}

#[test]
fn the_cutoff_parks_before_a_step_and_a_repeat_is_quiet() {
    let mut h = Harness::new();
    h.clock.set(2026, 12, 18, 16, 0);
    let f = flow(
        json!({"cutoff": "15:45"}),
        json!([{"name": "build", "run": "touch {{ home }}/built"}, {"name": "notify", "run": "true", "cutoff": false}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert!(!h.home().join("built").exists());
    assert!(!h.step_dir(1, "build").exists(), "nothing was prepared");
    assert_eq!(events(&h), vec![ev("flow.parked", Some("cutoff_passed"))]);
    let sent = &h.notifier.sent[0];
    assert_eq!(
        sent.command.as_deref(),
        Some("git-strata flow resume r-abcdefgh23")
    );
    assert!(
        sent.summary
            .as_deref()
            .unwrap()
            .contains("after local midnight")
    );

    // 16:30 the same day: parked again, no second webhook.
    h.clock.set(2026, 12, 18, 16, 30);
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(h.notifier.sent.len(), 1);
    assert_eq!(file.transitions.len(), 4);

    // 09:00 the next day: the anchor moves and the run goes on.
    h.clock.set(2026, 12, 19, 9, 0);
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.day_anchor, "2026-12-19".parse::<LocalDate>().unwrap());
    assert!(h.home().join("built").exists());
}

#[test]
fn a_step_parked_before_its_first_attempt_can_be_skipped_or_rerun() {
    let f = flow(
        json!({"cutoff": "15:45"}),
        json!([{"name": "build", "run": "touch {{ home }}/built"}, {"name": "notify", "run": "true", "cutoff": false}]),
    );
    let mut h = Harness::new();
    h.clock.set(2026, 12, 18, 16, 0);
    assert_eq!(h.start(&f).unwrap().state, RunState::Parked);
    assert!(h.disk()["steps"].as_array().unwrap().is_empty());
    let file = h.resume(&f, skip("build")).unwrap();
    assert_eq!(file.state, RunState::Completed);
    let record = &file.steps[0];
    assert_eq!(
        (record.name.as_str(), record.reason.as_deref()),
        ("build", Some("skip_on_resume"))
    );
    assert_eq!(record.attempts, 0);
    assert!(!h.home().join("built").exists());

    // --rerun names the same step, which simply has not run yet: the
    // cutoff still applies to it.
    let mut h = Harness::new();
    h.clock.set(2026, 12, 18, 16, 0);
    assert_eq!(h.start(&f).unwrap().state, RunState::Parked);
    let file = h.resume(&f, rerun("build")).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.cursor.attempt, 1);
    assert_eq!(
        h.notifier.sent.len(),
        1,
        "the same stop is not announced twice"
    );
    h.clock.set(2026, 12, 19, 9, 0);
    let file = h.resume(&f, rerun("build")).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].attempts, 1);
}

#[test]
fn a_run_that_crosses_midnight_parks_with_day_rolled() {
    let mut h = Harness::new();
    h.clock.set(2026, 12, 18, 23, 58);
    h.script(
        "long",
        "n=$(cat count 2>/dev/null || echo 0); echo $((n+1)) > count; [ \"$n\" -ge 1 ]",
    );
    let f = flow(
        json!({"cutoff": "15:45"}),
        json!([
            // Not under the cutoff; its retry delay carries the run past midnight.
            scripted("long", json!({"cutoff": false, "error_policy": "retry", "max_retries": 1, "retry_delay_secs": 300})),
            {"name": "deploy", "run": "touch {{ home }}/deployed"},
        ]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        events(&h),
        vec![ev("flow.parked", Some("cutoff_day_rolled"))]
    );
    assert!(!h.home().join("deployed").exists());
}

#[test]
fn a_cutoff_is_checked_before_each_retry() {
    let mut h = Harness::new();
    h.clock.set(2026, 12, 18, 15, 40);
    h.script("flaky", "exit 1");
    let f = flow(
        json!({"cutoff": "15:45"}),
        json!([scripted(
            "flaky",
            json!({"error_policy": "retry", "max_retries": 5, "retry_delay_secs": 200})
        )]),
    );
    let file = h.start(&f).unwrap();
    // Attempt 1 at 15:40, retry at 15:43:20, then the delay passes 15:45.
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.steps[0].attempts, 2);
    assert_eq!(events(&h), vec![ev("flow.parked", Some("cutoff_passed"))]);
}

#[test]
fn a_busy_flow_lock_parks_and_a_busy_step_lock_follows_the_policy() {
    let mut h = Harness::new();
    h.locks.busy.insert("release".into());
    let f = flow(
        json!({"lock": "release"}),
        json!([{"name": "a", "run": "touch {{ home }}/ran"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        events(&h),
        vec![ev("flow.parked", Some("lock_unavailable"))]
    );
    assert!(!h.home().join("ran").exists());
    // Still held at resume: parked again, quietly. Then free.
    assert_eq!(
        h.resume(&f, Resume::default()).unwrap().state,
        RunState::Parked
    );
    assert_eq!(h.notifier.sent.len(), 1);
    h.locks.busy.clear();
    assert_eq!(
        h.resume(&f, Resume::default()).unwrap().state,
        RunState::Completed
    );

    let mut h = Harness::new();
    h.locks.busy.insert("tauri".into());
    let f = flow(
        json!({}),
        json!([{"name": "build", "run": "touch {{ home }}/ran", "lock": "tauri", "lock_wait_secs": 12}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("lock_unavailable"));
    // Asked at 0 s, 5 s and 10 s.
    assert_eq!(h.locks.calls, vec!["acquire tauri"; 3]);
    assert_eq!(h.clock.slept(), Duration::from_secs(10));
    assert!(!h.home().join("ran").exists());

    // Granted: held only while the step runs.
    let mut h = Harness::new();
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(h.locks.calls, vec!["acquire tauri", "release tauri"]);
}

#[test]
fn a_lost_flow_lock_parks_before_the_next_step() {
    let mut h = Harness::new();
    h.locks.lost.insert("release".into());
    let f = flow(
        json!({"lock": "release"}),
        json!([{"name": "a", "run": "touch {{ home }}/a"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(events(&h), vec![ev("flow.parked", Some("lock_lost"))]);
    assert!(!h.home().join("a").exists());
    assert!(
        file.locks.is_empty(),
        "a lost lock is neither suspended nor released"
    );
    assert_eq!(h.locks.calls, vec!["acquire release"]);
}

#[test]
fn a_lost_step_lock_lets_the_step_finish_then_parks() {
    let mut h = Harness::new();
    h.locks.lost.insert("tauri".into());
    let f = flow(
        json!({}),
        json!([
            {"name": "a", "run": "touch {{ home }}/a", "lock": "tauri"},
            {"name": "b", "run": "touch {{ home }}/b"},
        ]),
    );
    let file = h.start(&f).unwrap();
    assert!(h.home().join("a").exists());
    assert!(!h.home().join("b").exists());
    assert_eq!(serde_json::to_value(file.steps[0].status).unwrap(), "ok");
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(events(&h), vec![ev("flow.parked", Some("lock_lost"))]);
    assert_eq!(h.locks.calls, vec!["acquire tauri", "release tauri"]);
    // Resuming goes on with the next step.
    h.locks.lost.clear();
    assert_eq!(
        h.resume(&f, Resume::default()).unwrap().state,
        RunState::Completed
    );
    assert!(h.home().join("b").exists());
}

#[test]
fn an_unsent_event_is_sent_on_resume() {
    let mut h = Harness::new();
    h.script("flaky", "exit 1");
    h.notifier.fail = true;
    let f = flow(
        json!({}),
        json!([scripted("flaky", json!({"error_policy": "park"}))]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert!(h.notifier.sent.is_empty());
    assert_eq!(h.disk()["transitions"][1]["notify"], "pending");
    let original = h.disk()["transitions"][1]["diagnostics"].clone();
    assert_eq!(original["exit_code"], 1);

    h.notifier.fail = false;
    h.script("flaky", "exit 0");
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    // The old event first, with its original ID, then the new one.
    assert_eq!(json!(h.notifier.sent[0].diagnostics), original);
    assert!(h.notifier.sent[1].diagnostics.is_none());
    let ids: Vec<_> = h
        .notifier
        .sent
        .iter()
        .map(|s| (s.event.as_str(), s.event_id.as_str()))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("flow.parked", "r-abcdefgh23.2"),
            ("flow.completed", "r-abcdefgh23.4")
        ]
    );
}

#[test]
fn failure_projection_masks_values_and_uses_only_the_selected_check_fields() {
    for check in [false, true] {
        let mut h = Harness::new();
        let mut error = json!({"code":"InvalidInput", "message":"bad syntax env-canary var-canary",
            "detail":{"reason":"bad_arg","extra":"unrelated-canary"}});
        if check {
            error["code"] = json!("CheckFailed");
            error["detail"]["command"] = json!("tsc --noEmit --password cmd-canary");
            error["detail"]["exit_code"] = json!(2);
            error["detail"]["output_tail"] = json!(format!(
                "token=output-canary\n{}\nlast diagnostic env-canary var-canary",
                "🦀".repeat(800)
            ));
        }
        let reply = json!({"ok":false, "data":{"private":"data-canary"}, "error":error});
        h.script("bad", &format!("printf '%s\\n' '{reply}'; exit 1"));
        let f = flow(
            // A literal value can also be part of a credential label. Hiding
            // "pass" must not expose the argument after "--password".
            json!({"vars":{"val":"var-canary","mode":"pass"}, "env":{"TOKEN":"env-canary"}}),
            json!([scripted("bad", json!({}))]),
        );
        let file = h.start(&f).unwrap();
        let d = h.notifier.sent[0].diagnostics.as_ref().unwrap();
        let projected = d.error.as_ref().unwrap();
        assert_eq!(projected.reason.as_deref(), Some("bad_arg"));
        let message = projected.message.as_deref().unwrap();
        assert!(message.len() <= 1024);
        if check {
            assert!(
                message.contains("tsc --noEmit") && message.contains("last diagnostic"),
                "{message}"
            );
            assert_eq!(d.exit_code, Some(2));
        } else {
            assert!(message.contains("bad syntax"));
            assert_eq!(d.exit_code, Some(1));
        }
        assert!(!json!(file.transitions).to_string().contains("canary"));
        assert!(!json!(file.steps).to_string().contains("canary"));
        assert!(!format!("{file:?}").contains("canary"));
    }
}

#[test]
fn a_child_signal_takes_priority_over_the_check_exit_in_its_last_envelope() {
    let mut h = Harness::new();
    let reply = json!({"ok":false, "data":null, "error":{
        "code":"CheckFailed", "message":"failed",
        "detail":{"command":"tsc --noEmit", "exit_code":2}
    }});
    let script = format!("echo '{reply}'; kill -TERM $$");
    let f = flow(json!({}), json!([{"name":"check","run":script}]));
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(file.steps[0].signal, Some(libc::SIGTERM));
    let d = h.notifier.sent[0].diagnostics.as_ref().unwrap();
    assert_eq!(d.signal, Some(libc::SIGTERM));
    assert_eq!(d.exit_code, None);
    assert_eq!(d.error.as_ref().unwrap().code, "CheckFailed");
}

#[test]
fn flow_diagnostics_never_echo_private_reason_values_or_clipped_credentials() {
    for reason in ["env_canary", "var_canary", "ghp_canary"] {
        let mut h = Harness::new();
        let reply = json!({"ok":false, "data":null, "error":{
            "code":"CheckFailed", "message":"refused", "detail":{
                "reason":reason, "command":"tsc --token command-canary",
                "exit_code":7,
                "output_tail":format!("PASSWORD={}suffix-canary\nlast diagnostic", "x".repeat(9000)),
            }
        }});
        h.script("bad", &format!("printf '%s\\n' '{reply}'; exit 1"));
        let f = flow(
            json!({"vars":{"val":"var_canary"}, "env":{"TOKEN":"env_canary"}}),
            json!([scripted("bad", json!({}))]),
        );
        let file = h.start(&f).unwrap();
        let event = &h.notifier.sent[0];
        let d = event.diagnostics.as_ref().unwrap();
        assert_eq!(d.exit_code, Some(7));
        let message = d.error.as_ref().unwrap().message.as_deref().unwrap();
        assert!(message.contains("tsc") && message.contains("last diagnostic"));
        assert!(!json!(file.transitions).to_string().contains("canary"));
        assert!(!json!(file.steps).to_string().contains("canary"));
    }
}

#[test]
fn short_variables_preserve_compiler_codes_and_legacy_tail_masking_precedes_clipping() {
    let mut h = Harness::new();
    let suffix = "prefix-canary\nPASSWORD=second-canary\nsrc/token.ts(12,3): error TS1001: invalid syntax\nprivate t 1\n";
    let reply = json!({"ok":false, "data":null, "error":{
        "code":"CheckFailed", "message":"failed", "detail":{
            "command":"tsc --noEmit", "exit_code":2,
            "output_tail":format!("{}{suffix}", "x".repeat(8192 - suffix.len())),
        }
    }});
    h.script("bad", &format!("printf '%s\\n' '{reply}'; exit 1"));
    let f = flow(
        json!({"vars":{"mode":"t"}, "env":{"CI":"1"}}),
        json!([scripted("bad", json!({}))]),
    );
    let file = h.start(&f).unwrap();
    let d = h.notifier.sent[0].diagnostics.as_ref().unwrap();
    let message = d.error.as_ref().unwrap().message.as_deref().unwrap();
    assert!(message.contains("tsc --noEmit"), "{message}");
    assert!(
        message.contains("src/token.ts(12,3): error TS1001: invalid syntax"),
        "{message}"
    );
    assert!(
        message.contains("private [redacted] [redacted]"),
        "{message}"
    );
    assert!(!json!(file.transitions).to_string().contains("canary"));
}

#[test]
fn abort_releases_the_flow_lock_and_fails() {
    let mut h = Harness::new();
    h.script("flaky", "exit 1");
    let f = flow(
        json!({"lock": "release"}),
        json!([scripted("flaky", json!({"error_policy": "park"}))]),
    );
    assert_eq!(h.start(&f).unwrap().state, RunState::Parked);
    let abort = Resume {
        abort: true,
        ..Resume::default()
    };
    let file = h.resume(&f, abort).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(
        file.transitions.last().unwrap().reason,
        Some(Reason::Aborted)
    );
    let d = h
        .notifier
        .sent
        .last()
        .unwrap()
        .diagnostics
        .as_ref()
        .unwrap();
    assert!(d.step_reason.is_none() && d.exit_code.is_none() && d.error.is_none());
    assert_eq!(h.locks.calls.last().unwrap(), "release release");
    assert_eq!(
        events(&h),
        vec![
            ev("flow.parked", Some("step_failed")),
            ev("flow.failed", Some("aborted"))
        ]
    );
}

#[test]
fn an_interrupted_step_parks_and_its_outcome_needs_a_choice() {
    let mut h = Harness::new();
    h.script(
        "slow",
        "test -e marker && exit 0\ntouch started\nexec sleep 20\n",
    );
    let f = flow(json!({}), json!([scripted("slow", json!({}))]));
    let interrupt = h.interrupt.clone();
    let started = h.step_dir(1, "slow").join("started");
    let setter = thread::spawn(move || {
        for _ in 0..500 {
            if started.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        interrupt.store(true, Ordering::SeqCst);
    });
    let file = h.start(&f).unwrap();
    setter.join().unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.cursor.phase, Phase::Running, "the outcome is unknown");
    assert_eq!(events(&h), vec![ev("flow.parked", Some("interrupted"))]);

    h.interrupt.store(false, Ordering::SeqCst);
    let e = h.resume(&f, Resume::default()).unwrap_err();
    assert_eq!(reason_of(&e), "flow_resume_choice");
    fs::write(h.step_dir(1, "slow").join("marker"), "").unwrap();
    let file = h.resume(&f, rerun("slow")).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].attempts, 2);
}

#[test]
fn an_interrupt_before_a_step_parks_without_starting_it() {
    let mut h = Harness::new();
    h.interrupt.store(true, Ordering::SeqCst);
    let f = flow(
        json!({}),
        json!([{"name": "a", "run": "touch {{ home }}/ran"}]),
    );
    let file = h.start(&f).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.cursor.phase, Phase::Pending);
    assert!(!h.home().join("ran").exists());
    h.interrupt.store(false, Ordering::SeqCst);
    assert_eq!(
        h.resume(&f, Resume::default()).unwrap().state,
        RunState::Completed
    );
}

/// A run whose runner died while step 1 was running.
fn stale(h: &Harness, pgid: Option<i32>) {
    let layout = &h.context.layout;
    let lock = RunLock::acquire(layout).unwrap();
    let clock = &h.clock;
    let file = new_run_file(
        layout.run_id().clone(),
        "demo".into(),
        crate::cutoff::Clock::now(clock),
        "2026-12-18".parse().unwrap(),
        "deploy".into(),
    );
    let mut store = RunStore::create(layout, &lock, file).unwrap();
    let started = crate::run::timestamp(crate::cutoff::Clock::now(clock));
    // As the attempt's own write leaves it: cursor and record together.
    store
        .update(clock, |f| {
            f.cursor.phase = Phase::Running;
            f.cursor.pgid = pgid;
            f.steps.push(crate::run::StepRecord {
                evidence: None,
                index: 1,
                name: "deploy".into(),
                status: strata_handoff::StepStatus::Pending,
                reason: None,
                attempts: 1,
                exit: None,
                signal: None,
                error: None,
                started: Some(started),
                ended: None,
                event: None,
            });
        })
        .unwrap();
}

#[test]
fn a_stale_run_resumes_by_the_steps_idempotence() {
    let steps = |idempotent: bool| json!([{"name": "deploy", "run": "touch {{ home }}/deployed", "idempotent": idempotent}]);
    // Not idempotent: a human must look first.
    let mut h = Harness::new();
    stale(&h, None);
    let f = flow(json!({}), steps(false));
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(
        events(&h),
        vec![ev("flow.waiting_human", Some("step_interrupted"))]
    );
    assert_eq!(h.notifier.sent[0].gate.as_deref(), Some("inspect"));
    assert!(!h.home().join("deployed").exists());
    assert_eq!(
        reason_of(&h.resume(&f, Resume::default()).unwrap_err()),
        "flow_resume_choice"
    );
    let file = h.resume(&f, rerun("deploy")).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert!(h.home().join("deployed").exists());

    // Idempotent: run again without asking.
    let mut h = Harness::new();
    stale(&h, None);
    let file = h
        .resume(&flow(json!({}), steps(true)), Resume::default())
        .unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].attempts, 2);
    assert!(h.home().join("deployed").exists());
    assert_eq!(events(&h), vec![ev("flow.completed", None)]);

    // A choice given up front skips the extra webhook.
    let mut h = Harness::new();
    stale(&h, None);
    let file = h.resume(&f, skip("deploy")).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(events(&h), vec![ev("flow.completed", None)]);
    assert!(!h.home().join("deployed").exists());
}

#[test]
fn a_live_process_group_blocks_resume() {
    let mut h = Harness::new();
    let mut child = Command::new("/bin/sleep")
        .arg("20")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = child.id() as i32;
    stale(&h, Some(pgid));
    let f = flow(
        json!({}),
        json!([{"name": "deploy", "run": "true", "idempotent": true}]),
    );
    let e = h.resume(&f, rerun("deploy")).unwrap_err();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(e.code, Code::Busy);
    let detail = e.detail.unwrap();
    assert_eq!(detail["reason"], "flow_step_still_running");
    assert_eq!(detail["pgid"], pgid);
    assert_eq!(h.disk()["state"], "running", "nothing was taken over");
}

#[test]
fn a_live_runner_blocks_start_and_resume() {
    let mut h = Harness::new();
    let f = flow(json!({}), json!([{"name": "a", "run": "true"}]));
    let lock = RunLock::acquire(&h.context.layout).unwrap();
    let e = h.try_start(&f, NewRun::default()).unwrap_err();
    assert_eq!((e.code, reason_of(&e)), (Code::Busy, json!("flow_running")));
    drop(lock);
    h.start(&f).unwrap();
    let e = h.start(&f).unwrap_err();
    assert_eq!(e.code, Code::Exists);
}

#[test]
fn empty_and_mismatched_flows_are_refused_up_front() {
    let mut h = Harness::new();
    let empty = flow(json!({}), json!([]));
    let e = h.start(&empty).unwrap_err();
    assert_eq!(
        (e.code, reason_of(&e)),
        (Code::InvalidInput, json!("flow_invalid"))
    );
    assert!(!h.context.layout.run_json().exists());

    h.script("flaky", "exit 1");
    let f = flow(
        json!({}),
        json!([scripted("flaky", json!({"error_policy": "park"}))]),
    );
    h.start(&f).unwrap();
    let mut renamed = f.clone();
    renamed.name = "other".into();
    assert_eq!(
        reason_of(&h.resume(&renamed, Resume::default()).unwrap_err()),
        "flow_mismatch"
    );
    let mut reshaped = f.clone();
    reshaped.steps[0].name = "changed".into();
    assert_eq!(
        h.resume(&reshaped, Resume::default()).unwrap_err().code,
        Code::Corrupt
    );
}

#[test]
fn builtins_and_repo_paths_reach_the_command() {
    let mut h = Harness::new();
    h.context.session_dir = Some(h.home().join("session"));
    let f = flow(
        json!({}),
        json!([{
            "name": "probe", "repo": "hub",
            "run": "printf '%s\\n' \"$(pwd -P)\" {{ repo }} {{ repo_main }} {{ branch }} {{ date }} {{ origin_head }} {{ step_index }} > {{ home }}/probe"
        }]),
    );
    let new = NewRun {
        session: Some(SessionId::try_from("s-zdlxo47f".to_owned()).unwrap()),
        ..NewRun::default()
    };
    assert_eq!(h.start_with(&f, new).unwrap().state, RunState::Completed);
    let lines: Vec<String> = fs::read_to_string(h.home().join("probe"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let workspace = h.host.workspace.display().to_string();
    assert_eq!(
        lines,
        vec![
            workspace.clone(),
            "hub".into(),
            format!("{workspace}/main"),
            "main".into(),
            "2026-12-18".into(),
            "0123abcd".into(),
            "1".into(),
        ]
    );
    assert_eq!(h.host.origin_reads, 1);
}

#[test]
fn cutoff_while_queued_dequeues_parks_and_emits_flow_parked() {
    let mut h = Harness::new();
    // Anchor is 2026-12-18 10:00 (from FakeClock default); set cutoff to 10:00 so it is already passed.
    h.locks.busy.insert("build".into());
    h.locks.queue_waits = 5;
    let f = flow(
        json!({"lock": "build", "cutoff": "09:00"}),
        json!([{"name": "one", "run": "true"}]),
    );
    let new = NewRun {
        queue: true,
        settle_secs: 2,
        ..NewRun::default()
    };
    let file = h.start_with(&f, new).unwrap();
    assert_eq!(file.state, RunState::Parked);
    let last = file.transitions.last().unwrap();
    assert_eq!(last.reason, Some(Reason::CutoffWhileQueued));
    assert_eq!(last.event.as_deref(), Some(crate::EVENT_PARKED));
    assert!(
        h.locks.calls.iter().any(|c| c == "dequeue build"),
        "expected dequeue on cutoff_while_queued: {:?}",
        h.locks.calls
    );
    assert!(
        h.notifier
            .sent
            .iter()
            .any(|n| n.event == crate::EVENT_PARKED),
        "expected flow.parked webhook: {:?}",
        h.notifier.sent
    );
}

#[test]
fn queued_run_waits_then_claims_and_completes() {
    let mut h = Harness::new();
    h.locks.queue_waits = 2;
    let f = flow(
        json!({"lock": "build"}),
        json!([{"name": "one", "run": "true"}]),
    );
    let new = NewRun {
        queue: true,
        settle_secs: 1,
        ..NewRun::default()
    };
    let file = h.start_with(&f, new).unwrap();
    assert_eq!(file.state, RunState::Completed);
    let states: Vec<RunState> = file.transitions.iter().map(|t| t.to).collect();
    assert_eq!(
        states,
        vec![RunState::Queued, RunState::Running, RunState::Completed]
    );
    assert!(
        h.locks
            .calls
            .iter()
            .filter(|c| c.starts_with("enqueue build"))
            .count()
            >= 3
    );
    assert!(h.locks.calls.iter().any(|c| c == "acquire build"));
    assert!(h.locks.calls.iter().any(|c| c == "release build"));
}
