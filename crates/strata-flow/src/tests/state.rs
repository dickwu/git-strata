//! §1.4 transitions, §4.10 cutoffs and §4.11 envelope recognition.

use std::time::Duration;

use serde_json::json;
use strata_types::Code;

use crate::cutoff::{Cutoff, CutoffCheck, LocalDate, LocalTime, check_cutoff, step_cutoff};
use crate::envelope::{HumanGate, Judged, StepError, judge, parse_envelope};
use crate::exec::{Exit, Failure, Outcome};
use crate::runner::retry_delay;
use crate::tests::fixture::{envelope, flow};
use crate::{Reason, RunState, check_transition};

// ----- state machine -------------------------------------------------------

#[test]
fn every_row_of_the_transition_table_and_nothing_else() {
    use Reason::*;
    use RunState::*;
    let failed = [StepFailed, EngineError, CorruptState];
    let waiting = [
        NotTty,
        NotConfirmed,
        ConfirmUnavailable,
        DepsPending,
        ReviewBlocked,
        StepBlocked,
        OutcomeUnknown,
        StepInterrupted,
    ];
    let parked = [
        CutoffPassed,
        CutoffDayRolled,
        StepFailed,
        ReviewRoundsExhausted,
        LockUnavailable,
        LockLost,
        Interrupted,
        WaitUntilTimeout,
    ];
    let unqueued = [
        CutoffWhileQueued,
        CutoffPassed,
        CutoffDayRolled,
        LockUnavailable,
        Interrupted,
    ];
    let states = [
        Queued,
        Running,
        WaitingHuman,
        Parked,
        Completed,
        Failed,
        RunState::Canceled,
    ];
    let reasons = std::iter::once(None).chain(Reason::ALL.iter().copied().map(Some));
    let reasons: Vec<_> = reasons.collect();
    let mut allowed = 0;
    for from in std::iter::once(None).chain(states.iter().copied().map(Some)) {
        for to in states {
            for &reason in &reasons {
                let expected = match (from, to) {
                    (None, Running | Queued) => reason.is_none(),
                    (Some(Queued), Running) => reason.is_none(),
                    (Some(Queued), Parked) => reason.is_some_and(|r| unqueued.contains(&r)),
                    (Some(Queued), Failed) => matches!(reason, Some(EngineError | CorruptState)),
                    (Some(Completed | Failed | RunState::Canceled), _) => false,
                    (Some(_), RunState::Canceled) => reason == Some(Reason::Canceled),
                    (Some(Running), Completed) => reason.is_none(),
                    (Some(Running), Failed) => reason.is_some_and(|r| failed.contains(&r)),
                    (Some(Running), WaitingHuman) => reason.is_some_and(|r| waiting.contains(&r)),
                    (Some(Running), Parked) => reason.is_some_and(|r| parked.contains(&r)),
                    (Some(WaitingHuman | Parked), Running | Queued) => reason.is_none(),
                    (Some(WaitingHuman | Parked), Failed) => reason == Some(Aborted),
                    _ => false,
                };
                let result = check_transition(from, to, reason);
                assert_eq!(result.is_ok(), expected, "{from:?} -> {to:?} ({reason:?})");
                if let Ok(event) = result {
                    allowed += 1;
                    assert_eq!(event, to.event());
                } else {
                    let e = result.unwrap_err();
                    assert_eq!(e.code, Code::InvalidInput);
                    assert_eq!(e.detail.unwrap()["reason"], "flow_transition");
                }
            }
        }
    }
    // New 2, from queued 1 + 5 + 2, canceled 4, from running 1 + 3 + 8 + 8,
    // from a stop 4 + 2.
    assert_eq!(allowed, 40);
}

#[test]
fn events_names_and_terminal_states() {
    for silent in [RunState::Running, RunState::Queued, RunState::Canceled] {
        assert_eq!(silent.event(), None);
    }
    assert_eq!(RunState::WaitingHuman.event(), Some("flow.waiting_human"));
    assert_eq!(RunState::Parked.event(), Some("flow.parked"));
    assert_eq!(RunState::Completed.event(), Some("flow.completed"));
    assert_eq!(RunState::Failed.event(), Some("flow.failed"));
    assert!(RunState::Completed.is_terminal() && RunState::Failed.is_terminal());
    assert!(RunState::Canceled.is_terminal() && !RunState::Queued.is_terminal());
    assert!(!RunState::Canceled.is_stopped() && !RunState::Queued.is_stopped());
    assert!(RunState::Parked.is_stopped() && RunState::WaitingHuman.is_stopped());
    assert!(!RunState::Running.is_stopped() && !RunState::Running.is_terminal());
    for &reason in Reason::ALL {
        let wire = serde_json::to_value(reason).unwrap();
        assert_eq!(wire, reason.as_str());
        assert_eq!(serde_json::from_value::<Reason>(wire).unwrap(), reason);
    }
    assert_eq!(
        serde_json::to_value(RunState::WaitingHuman).unwrap(),
        "waiting_human"
    );
}

// ----- cutoff --------------------------------------------------------------

fn at(day: u8, hour: u8, minute: u8) -> LocalTime {
    LocalTime {
        year: 2026,
        month: 12,
        day,
        hour,
        minute,
    }
}

#[test]
fn the_design_table_for_a_15_45_cutoff() {
    let cutoff = Cutoff::parse("15:45").unwrap();
    let day1 = at(18, 0, 0).date();
    // Started 14:00; the next step is reached at 15:50.
    assert_eq!(
        check_cutoff(cutoff, &at(18, 14, 0), day1),
        CutoffCheck::Open
    );
    assert_eq!(
        check_cutoff(cutoff, &at(18, 15, 50), day1),
        CutoffCheck::Passed
    );
    // Started at 16:00.
    assert_eq!(
        check_cutoff(cutoff, &at(18, 16, 0), day1),
        CutoffCheck::Passed
    );
    // A build from 15:30 ends at 00:10 the next day: early, but a new day.
    assert_eq!(
        check_cutoff(cutoff, &at(19, 0, 10), day1),
        CutoffCheck::DayRolled
    );
    // Past the cutoff and a new day: the date is checked first.
    assert_eq!(
        check_cutoff(cutoff, &at(19, 16, 0), day1),
        CutoffCheck::DayRolled
    );
    // Resumed the next day at 09:00: the anchor moves.
    let day2 = at(19, 9, 0).date();
    assert_eq!(check_cutoff(cutoff, &at(19, 9, 0), day2), CutoffCheck::Open);
    // "Before" is strict.
    assert_eq!(
        check_cutoff(cutoff, &at(19, 15, 44), day2),
        CutoffCheck::Open
    );
    assert_eq!(
        check_cutoff(cutoff, &at(19, 15, 45), day2),
        CutoffCheck::Passed
    );
    assert_eq!(CutoffCheck::Passed.reason(), Some(Reason::CutoffPassed));
    assert_eq!(
        CutoffCheck::DayRolled.reason(),
        Some(Reason::CutoffDayRolled)
    );
    assert_eq!(CutoffCheck::Open.reason(), None);
}

#[test]
fn cutoff_and_date_parsing() {
    for good in ["00:00", "23:59", "15:45"] {
        assert_eq!(Cutoff::parse(good).unwrap().to_string(), good);
    }
    for bad in [
        "24:00", "12:60", "9:30", "09:5", "0930", "", "ab:cd", "+1:00", "09:30:00",
    ] {
        assert!(Cutoff::parse(bad).is_none(), "{bad}");
    }
    let date: LocalDate = "2026-12-18".parse().unwrap();
    assert_eq!(date, at(18, 0, 0).date());
    assert_eq!(date.to_string(), "2026-12-18");
    assert_eq!(serde_json::to_value(date).unwrap(), "2026-12-18");
    for bad in [
        "2026-13-01",
        "2026-12-00",
        "2026-1-01",
        "26-12-18",
        "2026/12/18",
        "+026-12-18",
    ] {
        assert!(bad.parse::<LocalDate>().is_err(), "{bad}");
    }
}

#[test]
fn a_step_inherits_overrides_or_disables_the_flow_cutoff() {
    let f = flow(
        json!({"cutoff": "15:45"}),
        json!([
            {"name": "inherit", "run": "true"},
            {"name": "own", "run": "true", "cutoff": "12:00"},
            {"name": "off", "run": "true", "cutoff": false},
        ]),
    );
    let get = |i: usize| step_cutoff(&f, &f.steps[i]).unwrap().map(|c| c.to_string());
    assert_eq!(get(0).as_deref(), Some("15:45"));
    assert_eq!(get(1).as_deref(), Some("12:00"));
    assert_eq!(get(2), None);
    let none = flow(json!({}), json!([{"name": "a", "run": "true"}]));
    assert_eq!(step_cutoff(&none, &none.steps[0]).unwrap(), None);
    let bad = flow(
        json!({"cutoff": "25:00"}),
        json!([{"name": "a", "run": "true"}]),
    );
    let e = step_cutoff(&bad, &bad.steps[0]).unwrap_err();
    assert_eq!(e.code, Code::InvalidInput);
}

#[test]
fn retry_delays_double_up_to_five_minutes() {
    let secs = |base, n| retry_delay(base, n).as_secs();
    assert_eq!(
        (secs(10, 0), secs(10, 1), secs(10, 2), secs(10, 5)),
        (10, 20, 40, 300)
    );
    assert_eq!(secs(0, 3), 0);
    assert_eq!(secs(200, 1), 300);
    // A configured delay longer than the cap is not shortened.
    assert_eq!(secs(600, 0), 600);
    assert_eq!(secs(10, 200), 300);
    assert_eq!(retry_delay(u64::MAX, 63), Duration::from_secs(u64::MAX));
}

// ----- envelopes -----------------------------------------------------------

fn outcome(failure: Option<Failure>, stdout: &str) -> Outcome {
    Outcome {
        exit: Some(match &failure {
            Some(Failure::Exit(exit)) => *exit,
            _ => Exit::Code(0),
        }),
        failure,
        pgid: Some(4242),
        capture: None,
        stdout_tail: stdout.as_bytes().to_vec(),
        group_left: false,
        pipes_open: false,
        elapsed: Duration::from_millis(5),
    }
}

fn failed_with(stdout: &str) -> Outcome {
    outcome(Some(Failure::Exit(Exit::Code(1))), stdout)
}

#[test]
fn only_an_exact_three_key_last_line_is_an_envelope() {
    let ok = r#"{"ok":true,"data":{"pending_proposals":[612]},"error":null}"#;
    let parsed = parse_envelope(format!("noise\n{ok}\n\n  \n").as_bytes()).unwrap();
    assert!(parsed.ok && parsed.error.is_none() && parsed.pending_proposals());
    let empty = r#"{"ok":true,"data":{"pending_proposals":[]},"error":null}"#;
    assert!(
        !parse_envelope(empty.as_bytes())
            .unwrap()
            .pending_proposals()
    );

    let error = envelope("NotTty", Some("not_tty"), Some("deps approve"));
    let parsed = parse_envelope(error.as_bytes()).unwrap();
    let e = parsed.error.unwrap();
    assert_eq!(e.code, Some(Code::NotTty));
    assert_eq!(e.reason.as_deref(), Some("not_tty"));
    assert_eq!(e.command.as_deref(), Some("deps approve"));

    for not in [
        "".to_owned(),
        format!("{ok}\nlast line is text"),
        r#"{"ok":true,"data":null,"error":null,"extra":1}"#.to_owned(),
        r#"{"ok":true,"data":null}"#.to_owned(),
        r#"{"ok":true,"data":null,"error":{"code":"Busy","message":"x"}}"#.to_owned(),
        r#"{"ok":false,"data":null,"error":null}"#.to_owned(),
        r#"{"ok":false,"data":null,"error":{"code":"Busy"}}"#.to_owned(),
        r#"{"ok":"yes","data":null,"error":null}"#.to_owned(),
        r#"[1,2,3]"#.to_owned(),
    ] {
        assert!(parse_envelope(not.as_bytes()).is_none(), "{not}");
    }
    // An unknown code, an odd reason and a long command are kept out.
    let odd = r#"{"ok":false,"data":null,"error":{"code":"Brand New","message":"m","detail":{"reason":"Not Snake","command":"x;rm -rf /"}}}"#;
    let e = parse_envelope(odd.as_bytes()).unwrap().error.unwrap();
    assert_eq!((e.code, e.reason, e.command), (None, None, None));
}

#[test]
fn envelope_debug_never_shows_data() {
    let line = r#"{"ok":true,"data":{"token":"hunter2-secret"},"error":null}"#;
    let parsed = parse_envelope(line.as_bytes()).unwrap();
    let text = format!("{parsed:?}");
    assert!(!text.contains("hunter2"), "{text}");
    let outcome = outcome(None, line);
    assert!(!format!("{outcome:?}").contains("hunter2"));
    let check = envelope(
        "CheckFailed",
        Some("ghp_canary"),
        Some("test --token canary"),
    );
    let parsed = parse_envelope(check.as_bytes()).unwrap();
    assert!(!format!("{parsed:?}").contains("canary"));
}

fn human(reason: Reason, gate: Option<&str>, sub: Option<&str>) -> Judged {
    Judged::Human(HumanGate {
        reason,
        gate: gate.map(str::to_owned),
        sub_reason: sub.map(str::to_owned),
    })
}

fn judged(line: &str) -> Judged {
    let out = failed_with(line);
    judge(&out, parse_envelope(line.as_bytes()).as_ref(), true, false)
}

#[test]
fn the_design_mapping_table() {
    assert_eq!(
        judged(&envelope("NotTty", Some("not_tty"), Some("publish"))),
        human(Reason::NotTty, Some("publish"), None)
    );
    assert_eq!(
        judged(&envelope(
            "NotConfirmed",
            Some("plan_changed"),
            Some("publish")
        )),
        Judged::PlanChanged
    );
    for sub in [
        "cancelled",
        "timeout",
        "failed",
        "interrupted",
        "unexpected",
        "action_changed",
        "chain_moved",
        "remote_changed",
    ] {
        assert_eq!(
            judged(&envelope("NotConfirmed", Some(sub), Some("push"))),
            human(Reason::NotConfirmed, Some("push"), Some(sub))
        );
    }
    for sub in ["not_interactive", "passcode_not_set", "cannot_evaluate"] {
        assert_eq!(
            judged(&envelope("Unsupported", Some(sub), Some("publish"))),
            human(Reason::ConfirmUnavailable, Some("publish"), Some(sub))
        );
    }
    assert_eq!(
        judged(&envelope("Unknown", Some("push_timeout"), None)),
        human(Reason::OutcomeUnknown, Some("inspect"), None)
    );
    assert_eq!(
        judged(&envelope("Corrupt", Some("store"), None)),
        Judged::Corrupt(StepError {
            code: "Corrupt".into(),
            message: crate::envelope::Message::Text("refused".into()),
            reason: Some("store".into()),
            detail: None,
        })
    );
    // Any other code goes to the error policy, with code and reason.
    for (code, reason) in [
        ("Unsupported", Some("other")),
        ("Busy", Some("draining")),
        ("Conflict", None),
    ] {
        assert_eq!(
            judged(&envelope(code, reason, None)),
            Judged::Failed {
                reason: "exit_status",
                error: Some(StepError {
                    code: code.into(),
                    message: crate::envelope::Message::Text("refused".into()),
                    reason: reason.map(str::to_owned),
                    detail: None,
                })
            }
        );
    }
}

#[test]
fn strict_check_detail_accepts_old_runs_and_bounds_old_daemon_output() {
    let old = json!({"code":"CheckFailed","reason":null});
    let step: StepError = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(step).unwrap(), old);

    let mut record = old;
    record["detail"] = json!({
        "command":"private command", "exit_code":7,
        "output_tail":format!("{}private output", "汉".repeat(6000)),
        "spawn_error":"cannot open key: PASSWORD=spawn-canary",
        "unrelated":"discard this field"
    });
    let step: StepError = serde_json::from_value(record).unwrap();
    assert!(!format!("{step:?}").contains("private"));
    let saved = serde_json::to_value(step).unwrap();
    let tail = saved["detail"]["output_tail"].as_str().unwrap();
    assert!(tail.len() <= 8192 && tail.ends_with("private output"));
    assert_eq!(
        saved["detail"]["spawn_error"],
        "cannot open key: [redacted]"
    );
    assert!(saved["detail"].get("unrelated").is_none());
}

#[test]
fn unchanged_repo_cannot_hide_an_unsent_push_on_a_human_rerun() {
    let judged = |data, detail| {
        let reply = json!({"ok":false, "data":data, "error":{
            "code":"NoCommit","message":"the selected paths do not change B", "detail":detail
        }})
        .to_string();
        let parsed = parse_envelope(reply.as_bytes());
        judge(&failed_with(&reply), parsed.as_ref(), true, true)
    };
    let unchanged = json!({"repo":"app","base":"a".repeat(40)});
    for (entry, complete) in [
        (
            json!({"repo":"lib","push":null,"stopped":"Interrupted"}),
            false,
        ),
        (json!({"repo":"lib","push":null,"stopped":"Dropped"}), false),
        (
            json!({"repo":"lib","push":{"kind":"Refused","message":"rejected"}}),
            false,
        ),
        (json!({"repo":"lib","push":{"kind":"Unknown"}}), false),
        (json!({"repo":"lib","push":{"kind":"Pushed"}}), true),
        (json!({"repo":"lib","push":null}), true),
    ] {
        let mut detail = unchanged.clone();
        detail["already_published"] = json!([entry]);
        for outcome in [
            judged(json!(null), detail),
            judged(json!({"already_published":[entry]}), unchanged.clone()),
        ] {
            if complete {
                assert_eq!(outcome, Judged::Exited { no_commit: true });
            } else {
                assert!(matches!(outcome, Judged::Failed { .. }), "{entry}");
            }
        }
    }
    let mut detail = unchanged.clone();
    detail["published_before"] = json!([{"repo":"lib","push":{"kind":"Refused"}}]);
    let data = json!({"pushes":[{"repo":"lib","outcome":{"kind":"Unknown"}}]});
    for outcome in [judged(json!(null), detail), judged(data, unchanged)] {
        assert!(matches!(outcome, Judged::Failed { .. }));
    }
}

#[test]
fn a_push_state_other_than_equal_cannot_complete_an_after_human_rerun() {
    for detail in [
        json!({"repo":"tool"}),
        json!({"reason":"flow_step_failed","step":"push","step_error":{"code":"NoCommit"}}),
        json!({"reason":"client_timeout","state":"Equal"}),
        json!({"repo":"tool","base":null}),
        json!({"base":"invalid"}),
        json!({"command":"push"}),
        json!({"branch":"main","state":null}),
        json!({"state":"Absent"}),
        json!({"state":"Behind"}),
        json!({"state":"Diverged"}),
        json!({"state":"Rewound"}),
    ] {
        let reply = json!({"ok":false, "data":null, "error":{
            "code":"NoCommit", "message":"nothing to push", "detail":detail
        }})
        .to_string();
        let out = failed_with(&reply);
        let parsed = parse_envelope(reply.as_bytes());
        assert!(
            matches!(
                judge(&out, parsed.as_ref(), true, true),
                Judged::Failed { .. }
            ),
            "{detail}"
        );
    }
    for detail in [
        json!({"state":"Equal"}),
        json!({"repo":"tool","base":"a".repeat(40)}),
    ] {
        let reply = json!({"ok":false, "data":null, "error":{
            "code":"NoCommit", "message":"no change", "detail":detail
        }})
        .to_string();
        let parsed = parse_envelope(reply.as_bytes());
        assert_eq!(
            judge(&failed_with(&reply), parsed.as_ref(), true, true),
            Judged::Exited { no_commit: true }
        );
        for failure in [
            Failure::Timeout,
            Failure::Exit(Exit::Signal(9)),
            Failure::Exit(Exit::Code(2)),
        ] {
            let out = outcome(Some(failure), &reply);
            assert!(matches!(
                judge(&out, parsed.as_ref(), true, true),
                Judged::Failed { .. }
            ));
        }
    }
}

#[test]
fn judgement_order_and_its_exceptions() {
    let not_tty = envelope("NotTty", Some("not_tty"), Some("publish"));
    let parsed = parse_envelope(not_tty.as_bytes());
    // Gates come before a timeout.
    let timed_out = outcome(Some(Failure::Timeout), &not_tty);
    assert!(matches!(
        judge(&timed_out, parsed.as_ref(), false, false),
        Judged::Human(_)
    ));
    // An interrupt comes before everything.
    let stopped = outcome(Some(Failure::Interrupted), &not_tty);
    assert_eq!(
        judge(&stopped, parsed.as_ref(), true, false),
        Judged::Interrupted
    );
    // Then the timeout, then the exit status.
    let busy = envelope("Busy", None, None);
    let timed_out = outcome(Some(Failure::Timeout), &busy);
    let busy_env = parse_envelope(busy.as_bytes());
    assert!(matches!(
        judge(&timed_out, busy_env.as_ref(), true, false),
        Judged::Failed {
            reason: "timeout",
            ..
        }
    ));
    // `NoCommit` completes a step only on the rerun after a human.
    let no_commit = envelope("NoCommit", None, None);
    let out = failed_with(&no_commit);
    let env = parse_envelope(no_commit.as_bytes());
    assert_eq!(
        judge(&out, env.as_ref(), true, true),
        Judged::Exited { no_commit: true }
    );
    assert!(matches!(
        judge(&out, env.as_ref(), true, false),
        Judged::Failed { .. }
    ));
    // `git-strata` steps must print an envelope; others need not.
    let plain = outcome(None, "done\n");
    assert_eq!(
        judge(&plain, None, true, false),
        Judged::Failed {
            reason: "envelope_missing",
            error: None
        }
    );
    assert_eq!(
        judge(&plain, None, false, false),
        Judged::Exited { no_commit: false }
    );
    // Exit 0 with a failing envelope is still a failure.
    let quiet_failure = outcome(None, &busy);
    assert!(matches!(
        judge(&quiet_failure, busy_env.as_ref(), false, false),
        Judged::Failed {
            reason: "step_error",
            ..
        }
    ));
}
