//! §4.12 `run.json` and `run.lock`, and write-before-send (§1.4).

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use serde_json::Value;
use strata_handoff::HandoffFile;
use strata_types::Code;

use crate::cutoff::{Clock, LocalDate};
use crate::prewait::process_identity;
use crate::run::{
    ActionRequired, Notify, Phase, RunFile, RunLock, RunStore, TransitionInfo, event_id,
    new_run_file,
};
use crate::tests::fixture::{Recorder, TempDir, TestClock, layout, retry_busy, run_id};
use crate::{Reason, RunState};

fn new_file(clock: &TestClock) -> RunFile {
    let mut file = new_run_file(
        run_id(),
        "demo".into(),
        clock.now(),
        "2026-12-18".parse::<LocalDate>().unwrap(),
        "build".into(),
    );
    file.vars.insert("token".into(), "hunter2-secret".into());
    file
}

fn mode(path: &std::path::Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn parked(store: &mut RunStore, clock: &TestClock, quiet: bool) -> u64 {
    let info = TransitionInfo {
        step: Some("01-build".into()),
        summary: Some("the cutoff 15:45 has passed".into()),
        diagnostics: None,
        action: Some(ActionRequired {
            command: Some("git-strata flow resume r-abcdefgh23".into()),
            ..ActionRequired::default()
        }),
        verdict: None,
        also: None,
    };
    store
        .transition(
            clock,
            RunState::Parked,
            Some(Reason::CutoffPassed),
            info,
            quiet,
            |_| {},
        )
        .unwrap()
}

#[test]
fn private_modes_and_a_header_that_retention_can_read() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    assert_eq!(mode(&layout.flow()), 0o700);
    assert_eq!(mode(&layout.run_json()), 0o600);
    assert_eq!(mode(&layout.run_lock()), 0o600);
    let text = fs::read_to_string(store.path()).unwrap();
    assert!(text.starts_with(r#"{"schema_version":1,"run_id":"r-abcdefgh23","state":"running","#));
    let disk: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(disk["day_anchor"], "2026-12-18");
    assert_eq!(disk["cursor"]["phase"], "pending");
    assert_eq!(disk["transitions"][0]["event"], Value::Null);
    // No temporary file is left behind.
    let names: Vec<_> = fs::read_dir(layout.flow())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    // A second create refuses to replace it.
    let e = RunStore::create(&layout, &lock, new_file(&clock)).unwrap_err();
    assert_eq!(e.code, Code::Exists);
    assert_eq!(e.detail.unwrap()["reason"], "flow_exists");
}

#[test]
fn every_update_replaces_the_file_atomically_or_not_at_all() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let mut store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    let before = fs::metadata(store.path()).unwrap().ino();
    clock.set(2026, 12, 18, 10, 5);
    store
        .update(&clock, |f| f.cursor.phase = Phase::Running)
        .unwrap();
    assert_ne!(
        fs::metadata(store.path()).unwrap().ino(),
        before,
        "rewritten by rename"
    );
    assert_eq!(mode(store.path()), 0o600);
    let reopened = RunStore::open(&layout, &lock).unwrap();
    assert_eq!(reopened.file(), store.file());
    assert_eq!(reopened.file().cursor.phase, Phase::Running);

    // Too large for retention's limit: refused, and rolled back in memory.
    let disk = fs::read(store.path()).unwrap();
    let e = store
        .update(&clock, |f| {
            f.vars.insert("big".into(), "x".repeat(300 * 1024));
        })
        .unwrap_err();
    assert_eq!(e.code, Code::TooLarge);
    assert_eq!(fs::read(store.path()).unwrap(), disk);
    assert!(!store.file().vars.contains_key("big"));
    // So is a change that breaks the file's own rules.
    let e = store
        .update(&clock, |f| f.state = RunState::Completed)
        .unwrap_err();
    assert_eq!(e.code, Code::Corrupt);
    assert_eq!(store.file().state, RunState::Running);
    assert_eq!(fs::read(store.path()).unwrap(), disk);
}

#[test]
fn a_transition_is_on_disk_as_pending_before_it_is_sent() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 16, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let mut store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    let mut notifier = Recorder {
        run_json: Some(layout.run_json()),
        ..Recorder::default()
    };
    let seq = parked(&mut store, &clock, false);
    assert_eq!(seq, 2);
    let t = store.file().transitions.last().unwrap().clone();
    assert_eq!(t.event.as_deref(), Some("flow.parked"));
    assert_eq!(t.event_id.as_deref(), Some("r-abcdefgh23.2"));
    assert_eq!(t.notify, Some(Notify::Pending));
    assert_eq!(t.from, Some(RunState::Running));

    // The receiver is down: the event stays pending, the run goes on.
    notifier.fail = true;
    assert!(!store.deliver(&clock, seq, &mut notifier).unwrap());
    assert_eq!(store.pending(), vec![2]);
    let reopened = RunStore::open(&layout, &lock).unwrap();
    assert_eq!(reopened.pending(), vec![2]);

    // A later flush resends it with the same ID, once.
    notifier.fail = false;
    assert_eq!(store.flush(&clock, &mut notifier).unwrap(), 1);
    assert_eq!(store.flush(&clock, &mut notifier).unwrap(), 0);
    assert_eq!(notifier.attempts, 2);
    assert_eq!(notifier.sent.len(), 1);
    let sent = &notifier.sent[0];
    assert_eq!(sent.event_id, event_id(&run_id(), 2));
    assert_eq!(
        (sent.status.as_str(), sent.reason.as_deref()),
        ("parked", Some("cutoff_passed"))
    );
    assert_eq!(sent.step.as_deref(), Some("01-build"));
    assert_eq!(
        sent.command.as_deref(),
        Some("git-strata flow resume r-abcdefgh23")
    );
    let disk = RunStore::open(&layout, &lock).unwrap();
    assert_eq!(disk.file().transitions[1].notify, Some(Notify::Sent));
}

#[test]
fn quiet_transitions_and_impossible_ones() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 16, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let mut store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    let seq = parked(&mut store, &clock, true);
    let t = store.file().transitions.last().unwrap();
    assert_eq!((t.event.as_ref(), t.notify), (None, None));
    assert!(store.notice(seq).is_none());
    assert!(store.pending().is_empty());
    // Parked cannot complete, and nothing leaves a terminal state.
    let e = store
        .transition(
            &clock,
            RunState::Completed,
            None,
            TransitionInfo::default(),
            false,
            |_| {},
        )
        .unwrap_err();
    assert_eq!(e.detail.unwrap()["reason"], "flow_transition");
    store
        .transition(
            &clock,
            RunState::Failed,
            Some(Reason::Aborted),
            TransitionInfo::default(),
            false,
            |_| {},
        )
        .unwrap();
    let e = store
        .transition(
            &clock,
            RunState::Running,
            None,
            TransitionInfo::default(),
            false,
            |_| {},
        )
        .unwrap_err();
    assert_eq!(e.code, Code::InvalidInput);
    assert_eq!(store.file().seq, 3);
}

#[test]
fn milestone_events_share_the_sequence() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let mut store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    let mut notifier = Recorder {
        run_json: Some(layout.run_json()),
        ..Recorder::default()
    };
    let seq = store
        .step_event(&clock, 1, |f| {
            f.steps.push(crate::run::StepRecord {
                evidence: None,
                index: 1,
                name: "build".into(),
                status: strata_handoff::StepStatus::Ok,
                reason: None,
                attempts: 1,
                exit: Some(0),
                signal: None,
                error: None,
                started: None,
                ended: None,
                event: None,
            });
        })
        .unwrap();
    assert_eq!(seq, 2);
    assert!(store.deliver(&clock, seq, &mut notifier).unwrap());
    let sent = &notifier.sent[0];
    assert_eq!(sent.event, "step.completed");
    assert_eq!(sent.event_id, "r-abcdefgh23.2");
    assert_eq!(sent.step.as_deref(), Some("01-build"));
    assert_eq!(
        store.file().steps[0].event.as_ref().unwrap().notify,
        Notify::Sent
    );
    // The next transition continues the sequence.
    assert_eq!(parked(&mut store, &clock, false), 3);
}

#[test]
fn damaged_or_foreign_files_are_corrupt() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    let good: Value = serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
    let cases: [fn(&mut Value); 7] = [
        |v| v["state"] = "parked".into(),
        |v| v["unknown_key"] = 1.into(),
        |v| v["cursor"]["step"] = 0.into(),
        |v| v["cursor"]["pgid"] = 1.into(),
        |v| v["seq"] = 0.into(),
        |v| v["day_anchor"] = "18-12-2026".into(),
        |v| v["run_id"] = "r-zzzzzzzz22".into(),
    ];
    for (i, damage) in cases.iter().enumerate() {
        let mut bad = good.clone();
        damage(&mut bad);
        fs::write(store.path(), serde_json::to_vec(&bad).unwrap()).unwrap();
        let e = RunStore::open(&layout, &lock).unwrap_err();
        assert_eq!(e.code, Code::Corrupt, "case {i}");
    }
    fs::write(store.path(), b"{not json").unwrap();
    assert_eq!(
        RunStore::open(&layout, &lock).unwrap_err().code,
        Code::Corrupt
    );
    // A link in place of run.json is not followed.
    fs::remove_file(store.path()).unwrap();
    let elsewhere = dir.0.join("elsewhere.json");
    fs::write(&elsewhere, serde_json::to_vec(&good).unwrap()).unwrap();
    symlink(&elsewhere, store.path()).unwrap();
    assert!(RunStore::open(&layout, &lock).is_err());
}

#[test]
fn one_runner_at_a_time() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let lock = RunLock::acquire(&layout).unwrap();
    let e = RunLock::acquire(&layout).unwrap_err();
    assert_eq!(e.code, Code::Busy);
    let detail = e.detail.unwrap();
    assert_eq!(detail["reason"], "flow_running");
    assert_eq!(detail["retry_safe"], true);
    drop(lock);
    let again = retry_busy(|| RunLock::acquire(&layout)).unwrap();
    // A lock for one run does not open another run's file.
    let other = TempDir::new("run");
    let other_layout = crate::tests::fixture::layout(&other.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    assert!(RunStore::create(&other_layout, &again, new_file(&clock)).is_err());
}

#[test]
fn the_run_lock_names_its_runner() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let pid = std::process::id();
    let identity = process_identity(pid).unwrap();
    let text = || fs::read_to_string(layout.run_lock()).unwrap();
    assert_eq!(RunLock::live_pid(&layout), None);
    assert_eq!(RunLock::last_pid(&layout), None);

    let lock = RunLock::acquire(&layout).unwrap();
    assert_eq!(text(), format!("{pid}\n{identity}\n"));
    assert_eq!(RunLock::live_pid(&layout), Some(pid));

    // Any process can hold the lock for a moment. The name in the file counts
    // only while it is still that process.
    let named = |text: String| {
        fs::write(layout.run_lock(), text).unwrap();
        RunLock::live_pid(&layout)
    };
    assert_eq!(named(format!("{pid}\n{identity}0\n")), None, "PID reuse");
    assert_eq!(named(format!("{pid}\n")), Some(pid), "no identity");
    assert_eq!(named(String::new()), None, "written by v0.3.14");
    assert_eq!(named(format!("{pid}")), None, "still being written");
    assert_eq!(named("0\n".into()), None);
    drop(lock);

    // `flow cancel` holds the lock too, but it is not the runner.
    named("4711\nboot:12\n".into());
    let held = retry_busy(|| RunLock::hold(&layout)).unwrap();
    assert_eq!(text(), "4711\nboot:12\n");
    assert_eq!(RunLock::live_pid(&layout), None);
    assert_eq!(RunLock::last_pid(&layout), Some(4711));
    drop(held);
}

#[test]
fn a_symlinked_flow_directory_is_refused() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let target = dir.0.join("target");
    fs::create_dir(&target).unwrap();
    symlink(&target, layout.flow()).unwrap();
    let e = RunLock::acquire(&layout).unwrap_err();
    assert_eq!(e.code, Code::InvalidInput);
    assert_eq!(e.detail.unwrap()["reason"], "handoff_path");
}

#[test]
fn debug_output_names_variables_but_never_shows_values() {
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let file = new_file(&clock);
    let text = format!("{file:?}");
    assert!(text.contains("token"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    let bytes = file.encode().unwrap();
    assert!(String::from_utf8(bytes).unwrap().contains("hunter2-secret"));
}

#[test]
fn the_resolved_flow_is_frozen_once_and_read_back() {
    let dir = TempDir::new("run");
    let layout = layout(&dir.0);
    let flow = crate::tests::fixture::flow(
        serde_json::json!({"vars": {"who": "x"}}),
        serde_json::json!([{"name": "a", "run": "true"}]),
    );
    crate::run::freeze(&layout, &flow).unwrap();
    let path = crate::run::resolved_path(&layout);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(crate::run::frozen(&layout).unwrap(), flow);
    // Never replaced.
    let err = crate::run::freeze(&layout, &flow).unwrap_err();
    assert_eq!(err.code, Code::Exists);
    // Garbage is Corrupt and never quoted.
    fs::remove_file(&path).unwrap();
    fs::write(&path, "secret-garbage").unwrap();
    let err = crate::run::frozen(&layout).unwrap_err();
    assert_eq!(err.code, Code::Corrupt);
    assert!(!format!("{err:?}").contains("secret-garbage"));
    fs::remove_file(&path).unwrap();
    assert_eq!(
        crate::run::frozen(&layout).unwrap_err().code,
        Code::NoSuchPath
    );
}

#[test]
fn strict_inspection_waits_for_completion_without_taking_a_live_lock() {
    let dir = TempDir::new("probe");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let session = strata_types::SessionId::try_from("s-zdlxo47f".to_owned()).unwrap();
    let plan = "plan-abcdefgh".to_owned().try_into().unwrap();
    let inspect = || crate::runner::completed_strict(&dir.0, layout.run_id(), &session, &plan);
    assert_eq!(inspect().err().unwrap().code, Code::NoSuchPath);
    assert!(!layout.flow().exists());

    let lock = RunLock::acquire(&layout).unwrap();
    let mut file = new_file(&clock);
    file.session = Some(session.clone());
    let mut store = RunStore::create(&layout, &lock, file).unwrap();
    assert_eq!(inspect().err().unwrap().code, Code::Corrupt, "v1");
    store.update(&clock, |f| f.schema_version = 2).unwrap();
    let pending = || {
        let err = inspect().err().unwrap();
        assert_eq!(err.code, Code::Busy);
        assert_eq!(err.detail.unwrap()["reason"], "flow_running");
        assert!(!layout.lock().exists());
    };
    pending();
    for (state, reason) in [
        (RunState::WaitingHuman, Some(Reason::NotTty)),
        (RunState::Queued, None),
        (RunState::Parked, Some(Reason::Interrupted)),
    ] {
        store
            .transition(
                &clock,
                state,
                reason,
                TransitionInfo::default(),
                false,
                |_| {},
            )
            .unwrap();
        pending();
    }
    store
        .transition(
            &clock,
            RunState::Canceled,
            Some(Reason::Canceled),
            TransitionInfo::default(),
            false,
            |_| {},
        )
        .unwrap();
    assert!(inspect().unwrap().is_none());
    assert!(!layout.lock().exists());
}

#[test]
fn strict_completion_uses_the_transition_time_even_with_a_late_notification() {
    let dir = TempDir::new("completion");
    let layout = layout(&dir.0);
    let clock = TestClock::at(2026, 12, 18, 10, 0);
    let lock = RunLock::acquire(&layout).unwrap();
    let mut store = RunStore::create(&layout, &lock, new_file(&clock)).unwrap();
    let at = clock.now();
    let seq = store
        .transition(
            &clock,
            RunState::Completed,
            None,
            TransitionInfo::default(),
            false,
            |f| {
                f.cursor.phase = Phase::Done;
            },
        )
        .unwrap();
    assert_eq!(store.file().completed_at().unwrap(), at);
    clock.set(2026, 12, 18, 11, 0);
    assert!(
        store
            .deliver(&clock, seq, &mut Recorder::default())
            .unwrap()
    );
    assert_ne!(store.file().updated.0, at);
    assert_eq!(store.file().completed_at().unwrap(), at);

    let changes: [fn(&mut RunFile); 9] = [
        |f| f.cursor.phase = Phase::Running,
        |f| f.cursor.pgid = Some(123),
        |f| {
            f.wait = Some(crate::run::Wait {
                reason: Reason::NotTty,
                gate: None,
                commands: vec![],
                proposals: vec![],
                since: f.created,
            })
        },
        |f| f.transitions[1].from = Some(RunState::Parked),
        |f| f.transitions[1].reason = Some(Reason::StepFailed),
        |f| f.transitions[0].to = RunState::Queued,
        |f| f.transitions[0].seq = 2,
        |f| f.seq += 1,
        |f| f.transitions.clear(),
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let mut file = store.file().clone();
        change(&mut file);
        assert!(file.completed_at().is_err(), "case {n}");
    }
}
