//! `review_loop` (§4.8) and `gate: "deps"` (§4.11) steps end to end, with
//! a fake reviewer that writes fixed verdicts and fake proposals.

use std::fs;

use serde_json::{Value, json};
use strata_types::{RepoName, SessionId};

use crate::Reason;
use crate::RunState;
use crate::run::Phase;
use crate::runner::{NewRun, Proposal, ProposalState, Resume};
use crate::tests::fixture::{Harness, RUN_ID, flow, scripted};

const SESSION: &str = "s-zdlxo47f";

fn session() -> SessionId {
    SessionId::try_from(SESSION.to_owned()).unwrap()
}

fn with_session() -> NewRun {
    NewRun {
        session: Some(session()),
        ..NewRun::default()
    }
}

fn ev(event: &str, reason: Option<&str>) -> (String, Option<String>) {
    (event.to_owned(), reason.map(str::to_owned))
}

/// `review.sh ROUND VERDICT FINDINGS` writes the verdict named on line
/// ROUND of `statuses` (none for `none`); `fix.sh ROUND STATUS FINDINGS`
/// fails while `fix_fails` exists. Both log to `calls`.
fn reviewer(h: &Harness, statuses: &str) {
    fs::write(h.home().join("statuses"), statuses).unwrap();
    h.script(
        "review",
        &format!(
            r#"dir=$(dirname "$0")
status=$(sed -n "$1p" "$dir/statuses")
echo "reviewed $1" >> "$dir/calls"
echo "reviewer output round $1"
[ "$status" = none ] && exit 0
printf 'finding %s\n' "$1" > "$3"
printf '{{"schema_version":1,"run_id":"{RUN_ID}","kind":"review","round":%s,"scope":"code","status":"%s","blocking":2,"non_blocking":0,"summary":"two findings","findings":"findings.md","created":"2026-12-18T10:00:00Z"}}' "$1" "$status" > "$2"
"#
        ),
    );
    h.script(
        "fix",
        r#"dir=$(dirname "$0")
test -f "$3" || exit 3
echo "fix $1 $2" >> "$dir/calls"
[ -e "$dir/fix_fails" ] && exit 1
exit 0
"#,
    );
}

fn calls(h: &Harness) -> Vec<String> {
    fs::read_to_string(h.home().join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn review_flow(extra: Value) -> crate::Flow {
    let mut loop_ = json!({
        "scope": "code",
        "review": {"run": "sh {{ home }}/review.sh {{ review.round }} {{ review.verdict_path }} {{ review.findings }}"},
        "fix": {"run": "sh {{ home }}/fix.sh {{ review.round }} {{ review.status }} {{ review.findings }}"},
    });
    for (key, value) in extra.as_object().unwrap() {
        loop_[key] = value.clone();
    }
    flow(
        json!({}),
        json!([
            {"name": "review", "review_loop": loop_},
            {"name": "after", "run": "echo {{ verdict.status }} > {{ home }}/after"},
        ]),
    )
}

fn review_dir(h: &Harness, dir: &str) -> std::path::PathBuf {
    h.context.layout.run_dir().join("reviews").join(dir)
}

#[test]
fn a_review_loop_fixes_then_approves_quietly() {
    let mut h = Harness::new();
    reviewer(&h, "changes_requested\napproved\n");
    let f = review_flow(json!({}));
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Completed, "{file:?}");
    assert_eq!(
        calls(&h),
        ["reviewed 1", "fix 1 changes_requested", "reviewed 2"]
    );
    // Approved and changes_requested rounds send nothing.
    assert_eq!(h.notifier.events(), vec![ev("flow.completed", None)]);
    assert_eq!(file.cursor.review_round, None, "the next step resets it");
    // The loop's verdict is the next step's `verdict`.
    assert_eq!(
        fs::read_to_string(h.home().join("after")).unwrap().trim(),
        "approved"
    );

    let r1: Value =
        serde_json::from_slice(&fs::read(review_dir(&h, "r1-code").join("request.json")).unwrap())
            .unwrap();
    assert_eq!(r1["previous"], Value::Null);
    assert_eq!(r1["target"]["session"], SESSION);
    assert_eq!(
        r1["target"]["diff_hint"],
        format!("git-strata diff --session {SESSION}")
    );
    let r2: Value =
        serde_json::from_slice(&fs::read(review_dir(&h, "r2-code").join("request.json")).unwrap())
            .unwrap();
    assert_eq!(
        r2["previous"],
        json!({"verdict": "reviews/r1-code/verdict.json", "findings": "reviews/r1-code/findings.md"})
    );
    // Only the three files of §3.2 under each review directory.
    let mut names: Vec<String> = fs::read_dir(review_dir(&h, "r1-code"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["findings.md", "request.json", "verdict.json"]);
    // Both commands append to the outer step's run.log, with round lines.
    let log = fs::read_to_string(h.step_dir(1, "review").join("run.log")).unwrap();
    for needle in [
        "review attempt 1 round 1 review",
        "review attempt 1 round 1 fix",
        "review attempt 1 round 2 review",
        "reviewer output round 2",
    ] {
        assert!(log.contains(needle), "{needle} missing from {log}");
    }
}

#[test]
fn exhausted_rounds_park_and_resume_reviews_the_last_round_again() {
    let mut h = Harness::new();
    reviewer(&h, "changes_requested\nchanges_requested\n");
    let f = review_flow(json!({"max_rounds": 2}));
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(
        calls(&h),
        ["reviewed 1", "fix 1 changes_requested", "reviewed 2"]
    );
    assert_eq!(
        h.notifier.events(),
        vec![ev("flow.parked", Some("review_rounds_exhausted"))]
    );
    let sent = &h.notifier.sent[0];
    assert_eq!(sent.also.as_deref(), Some("review.blocked"));
    assert_eq!(sent.step.as_deref(), Some("01-review"));
    assert_eq!(file.cursor.review_round, Some(2));
    assert_eq!(file.cursor.phase, Phase::Pending);
    let last = file.transitions.last().unwrap();
    assert_eq!(
        last.verdict.as_deref(),
        Some(review_dir(&h, "r2-code").join("verdict.json").as_path())
    );

    // A human fixed it by hand; the last round is reviewed afresh.
    fs::write(h.home().join("statuses"), "changes_requested\napproved\n").unwrap();
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(
        calls(&h),
        [
            "reviewed 1",
            "fix 1 changes_requested",
            "reviewed 2",
            "reviewed 2"
        ]
    );
}

#[test]
fn exhausted_rounds_with_on_exhausted_abort_fail_the_run() {
    let mut h = Harness::new();
    reviewer(&h, "changes_requested\n");
    let f = review_flow(json!({"max_rounds": 1, "on_exhausted": "abort"}));
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(calls(&h), ["reviewed 1"], "no fix in the last round");
    assert_eq!(
        h.notifier.events(),
        vec![ev("flow.failed", Some("step_failed"))]
    );
    assert_eq!(h.notifier.sent[0].also.as_deref(), Some("review.blocked"));
    assert_eq!(
        file.steps[0].reason.as_deref(),
        Some("review_rounds_exhausted")
    );
}

#[test]
fn a_blocked_review_waits_for_a_human_then_reviews_the_round_again() {
    let mut h = Harness::new();
    reviewer(&h, "blocked\n");
    let f = review_flow(json!({}));
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.cursor.phase, Phase::Gate);
    assert_eq!(file.wait.as_ref().unwrap().reason, Reason::ReviewBlocked);
    assert_eq!(
        h.notifier.events(),
        vec![ev("flow.waiting_human", Some("review_blocked"))]
    );
    assert_eq!(h.notifier.sent[0].also.as_deref(), Some("review.blocked"));
    let verdict: Value = serde_json::from_str(file.verdict.as_deref().unwrap()).unwrap();
    assert_eq!(verdict["status"], "blocked");
    assert_eq!(
        file.transitions.last().unwrap().verdict.as_deref(),
        Some(review_dir(&h, "r1-code").join("verdict.json").as_path())
    );

    fs::write(h.home().join("statuses"), "approved\n").unwrap();
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(calls(&h), ["reviewed 1", "reviewed 1"]);
    assert_eq!(file.steps[0].reason.as_deref(), Some("rerun_after_human"));
}

#[test]
fn a_missing_verdict_fails_the_attempt_through_the_error_policy() {
    let mut h = Harness::new();
    reviewer(&h, "none\n");
    let f = flow(
        json!({}),
        json!([{"name": "review", "error_policy": "retry", "max_retries": 1,
        "retry_delay_secs": 0, "retry_then": "park",
        "review_loop": {
            "scope": "code",
            "review": {"run": "sh {{ home }}/review.sh {{ review.round }} {{ review.verdict_path }} {{ review.findings }}"},
            "fix": {"run": "true"},
        }}]),
    );
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(calls(&h), ["reviewed 1", "reviewed 1"]);
    assert_eq!(file.steps[0].reason.as_deref(), Some("verdict_missing"));
    assert_eq!(file.steps[0].attempts, 2);
    assert_eq!(
        h.notifier.events(),
        vec![ev("flow.parked", Some("step_failed"))]
    );
    assert_eq!(h.notifier.sent[0].also, None);
}

#[test]
fn a_failed_fix_is_run_again_on_resume_without_a_new_review() {
    let mut h = Harness::new();
    reviewer(&h, "changes_requested\napproved\n");
    fs::write(h.home().join("fix_fails"), "").unwrap();
    let f = flow(
        json!({}),
        json!([{"name": "review", "error_policy": "park",
        "review_loop": {
            "scope": "code",
            "review": {"run": "sh {{ home }}/review.sh {{ review.round }} {{ review.verdict_path }} {{ review.findings }}"},
            "fix": {"run": "sh {{ home }}/fix.sh {{ review.round }} {{ review.status }} {{ review.findings }}"},
        }}]),
    );
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.cursor.review_round, Some(1));
    fs::remove_file(h.home().join("fix_fails")).unwrap();
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(
        calls(&h),
        [
            "reviewed 1",
            "fix 1 changes_requested",
            "fix 1 changes_requested",
            "reviewed 2"
        ]
    );
}

#[test]
fn a_review_loop_without_a_session_fails_without_running() {
    let mut h = Harness::new();
    reviewer(&h, "approved\n");
    let file = h.start(&review_flow(json!({}))).unwrap();
    assert_eq!(file.state, RunState::Failed);
    assert!(calls(&h).is_empty());
}

// ----- deps gate -----------------------------------------------------------

fn hub() -> RepoName {
    RepoName::try_from("hub".to_owned()).unwrap()
}

fn proposal(id: u64, session: Option<&str>, state: ProposalState) -> Proposal {
    Proposal {
        id,
        repo: hub(),
        session: session.map(|s| SessionId::try_from(s.to_owned()).unwrap()),
        state,
    }
}

fn gate_flow(gate: Value) -> crate::Flow {
    let mut step = json!({"name": "deps-gate", "gate": "deps"});
    for (key, value) in gate.as_object().unwrap() {
        step[key] = value.clone();
    }
    flow(
        json!({"repo": "hub"}),
        json!([step, {"name": "after", "run": "true"}]),
    )
}

#[test]
fn a_deps_gate_passes_without_pending_proposals_in_its_scope() {
    let mut h = Harness::new();
    h.host.deps = vec![
        proposal(1, Some(SESSION), ProposalState::AwaitingPublish),
        proposal(2, Some(SESSION), ProposalState::Applied),
        proposal(3, Some("s-otherabc"), ProposalState::Pending),
        proposal(4, None, ProposalState::Pending),
    ];
    let file = h.start_with(&gate_flow(json!({})), with_session()).unwrap();
    assert_eq!(file.state, RunState::Completed, "{file:?}");
    assert_eq!(file.steps[0].status, strata_handoff::StepStatus::Ok);
    assert_eq!(h.notifier.events(), vec![ev("flow.completed", None)]);
}

#[test]
fn a_deps_gate_waits_quietly_follows_a_replacement_and_passes_once_applied() {
    let mut h = Harness::new();
    h.host.deps = vec![
        proposal(612, Some(SESSION), ProposalState::Pending),
        proposal(9, Some("s-otherabc"), ProposalState::Pending),
    ];
    let f = gate_flow(json!({"lock": "gate-lock"}));
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.cursor.phase, Phase::Gate);
    let wait = file.wait.as_ref().unwrap();
    assert_eq!(wait.reason, Reason::DepsPending);
    assert_eq!(wait.gate.as_deref(), Some("deps_approve"));
    assert_eq!(wait.proposals, [612]);
    assert_eq!(wait.commands, ["git-strata deps approve 612"]);
    let sent = &h.notifier.sent[0];
    assert_eq!(
        (sent.event.as_str(), sent.reason.as_deref()),
        ("flow.waiting_human", Some("deps_pending"))
    );
    assert_eq!(sent.gate.as_deref(), Some("deps_approve"));
    assert_eq!(sent.command.as_deref(), Some("git-strata deps approve 612"));
    assert_eq!(
        sent.summary.as_deref(),
        Some("hub: dependency proposal 612 is pending approval")
    );
    assert!(h.locks.calls.is_empty(), "a gate takes no step lock");

    // Still pending: waiting again, without a second event.
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(h.notifier.sent.len(), 1);

    // 612 was replaced by 613, from main: the gate follows it.
    h.host.deps[0].state = ProposalState::Superseded { by: 613 };
    h.host
        .deps
        .push(proposal(613, None, ProposalState::Pending));
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    assert_eq!(file.wait.as_ref().unwrap().proposals, [613]);
    assert_eq!(h.notifier.sent.len(), 2, "a new proposal is announced");
    assert_eq!(
        h.notifier.sent[1].command.as_deref(),
        Some("git-strata deps approve 613")
    );

    h.host.deps[2].state = ProposalState::Applied;
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("deps_approved"));
}

#[test]
fn a_repo_scoped_gate_lists_every_pending_proposal() {
    let mut h = Harness::new();
    h.host.deps = vec![
        proposal(7, None, ProposalState::Pending),
        proposal(8, Some("s-otherabc"), ProposalState::Pending),
    ];
    let file = h
        .start_with(
            &gate_flow(json!({"scope": "repo", "repos": ["hub"]})),
            NewRun::default(),
        )
        .unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    let wait = file.wait.as_ref().unwrap();
    assert_eq!(wait.proposals, [7, 8]);
    let sent = &h.notifier.sent[0];
    assert_eq!(sent.command.as_deref(), Some("git-strata deps approve 7"));
    assert_eq!(
        sent.summary.as_deref(),
        Some(
            "hub: dependency proposal 7 is pending approval (2 pending in all); then: git-strata deps approve 8"
        )
    );
}

#[test]
fn unreadable_proposals_fail_the_gate_through_the_error_policy() {
    let mut h = Harness::new();
    h.host.deps_down = true;
    let f = gate_flow(json!({"error_policy": "park"}));
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.steps[0].reason.as_deref(), Some("deps_unavailable"));
    h.host.deps_down = false;
    let file = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(file.state, RunState::Completed);
}

#[test]
fn gate_and_review_scripts_are_still_skippable() {
    let mut h = Harness::new();
    h.script("noop", "exit 0");
    h.host.deps = vec![proposal(5, Some(SESSION), ProposalState::Pending)];
    let f = flow(
        json!({"repo": "hub"}),
        json!([{"name": "deps-gate", "gate": "deps"}, scripted("noop", json!({}))]),
    );
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman);
    let skip = Resume {
        skip: Some("deps-gate".into()),
        ..Resume::default()
    };
    let file = h.resume(&f, skip).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.steps[0].reason.as_deref(), Some("skip_on_resume"));
}

// ---- strict publish ------------------------------------------------------

fn strict_flow(h: &Harness) -> crate::Flow {
    fs::write(h.host.workspace.join("file"), "a").unwrap();
    h.script(
        "test",
        r#"set -e
dir=$(dirname "$0")
value=$(cat file)
echo "$1 $value" >> "$dir/calls"
test "$PWD" = "$2"
test "$value" = "$(cat "$STRATA_FLOW_DIFF")"
test "$value" = "$(cat "$3/hub/file")"
test "$(cat "$4/file")" = 0
echo build > "$STRATA_FLOW_OUTPUT_DIR/result"
if test -f "$dir/mutate"; then echo dirty > file; fi
if test "$value" = b && test -f "$dir/fail-b"; then exit 17; fi
"#,
    );
    h.script(
        "strict-review",
        r#"set -e
dir=$(dirname "$0")
value=$(cat file)
echo "review $value $1" >> "$dir/calls"
test "$value" = "$(cat "$5")"
test -s "$STRATA_FLOW_OUTPUT_DIR/result"
status=approved
if test -f "$dir/blocked"; then status=blocked
elif test "$value" = a && test -f "$dir/fix"; then status=changes_requested
fi
if test -f "$dir/mutate-review"; then echo dirty > file; fi
if test -f "$dir/concurrent-edit"; then echo b > "$dir/workspace/file"; fi
printf '{"schema_version":2,"run_id":"%s","kind":"review","round":%s,"scope":"code","version":%s,"status":"%s","blocking":0,"non_blocking":0,"summary":"review","findings":"findings.md","created":"2026-12-18T10:00:00Z"}' "$STRATA_FLOW_RUN_ID" "$1" "$2" "$status" > "$3"
echo "fix it" > "$4"
"#,
    );
    flow(
        json!({"repo":"hub", "strict_publish":{"paths":{"hub":["file"]},"tests":["unit","suite"]},
               "defaults":{"error_policy":"park"}}),
        json!([
            {"name":"unit", "run":"sh {{ home }}/test.sh unit {{ repo_dir }} {{ session_dir }} {{ repo_main }}"},
            {"name":"suite", "run":"sh {{ home }}/test.sh suite {{ repo_dir }} {{ session_dir }} {{ repo_main }}"},
            {"name":"review", "review_loop": {
                "scope":"code", "max_rounds":2,
                "review":{"run":"sh {{ home }}/strict-review.sh {{ review.round }} {{ review.version }} {{ review.verdict_path }} {{ review.findings }} {{ review.diff }}"},
                "fix":{"run":"test -s {{ review.findings }} && echo fix >> {{ home }}/calls && echo b > file"}
            }},
            {"name":"publish","gate":"publish"}
        ]),
    )
}

fn skip(name: &str) -> Resume {
    Resume {
        skip: Some(name.into()),
        ..Resume::default()
    }
}

fn rerun(name: &str) -> Resume {
    Resume {
        rerun: Some(name.into()),
        ..Resume::default()
    }
}

fn touch(h: &Harness, name: &str) {
    fs::write(h.home().join(name), "").unwrap();
}

fn read_json(path: &std::path::Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn strict_detached_prewait_sees_the_source_before_any_candidate_exists() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    f.wait_until = Some(crate::WaitUntil {
        command: "test {{ repo_dir }} = {{ home }}/workspace && test -s {{ repo_dir }}/file".into(),
        interval_secs: 1,
        settle_secs: 0,
        timeout_secs: Some(3),
    });
    let queued = h.prepare_detached(&f, with_session()).unwrap();
    assert_eq!(queued.schema_version, 2);
    assert!(queued.evidence.is_none() && h.host.plans.is_empty());
    let done = h.run_detached(&f).unwrap();
    assert_eq!(done.state, RunState::Completed, "{done:?}");
    assert_eq!(done.prewait.unwrap().probes, 1);
    assert_eq!(h.host.plans.len(), 1);
    assert_eq!(h.host.published, [h.host.plans[0].id.clone()]);
}

#[test]
fn strict_fix_retests_the_new_tree_before_review_and_publishes_only_that_plan() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    touch(&h, "fix");
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Completed, "{file:?}");
    assert_eq!(
        calls(&h),
        [
            "unit a",
            "suite a",
            "review a 1",
            "fix",
            "unit b",
            "suite b",
            "review b 2"
        ]
    );
    assert_eq!(h.host.plans.len(), 2);
    assert_eq!(h.host.published, [h.host.plans[1].id.clone()]);
    let e = file.evidence.unwrap();
    assert_eq!(e.round, 2);
    assert_eq!(e.version.repos[&hub()].tree.as_str(), "b".repeat(40));
    assert_eq!(file.schema_version, 2);
    for step in &file.steps {
        assert_eq!(step.evidence.as_ref(), Some(&e), "{step:?}");
        assert_eq!(step.status, strata_handoff::StepStatus::Ok);
    }
    for (i, step) in file.steps.iter().take(2).enumerate() {
        assert_eq!((step.attempts, step.exit), (2, Some(0)), "{i}");
    }
    let request = read_json(&review_dir(&h, "r2-code").join("request.json"));
    assert_eq!(request["version"], json!(e.version));
    assert_eq!(
        request["previous"]["verdict"],
        "reviews/r1-code/verdict.json"
    );
    assert_ne!(
        request["target"]["repos"]["hub"]["workspace"],
        json!(h.host.workspace)
    );
}

#[test]
fn strict_a_cannot_cover_failed_skipped_or_missing_tests_for_b() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    touch(&h, "fix");
    touch(&h, "fail-b");
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked, "{file:?}");
    assert_eq!(file.cursor.name, "unit");
    assert_eq!(file.cursor.review_round, Some(2));
    assert_eq!(file.steps[0].exit, Some(17));
    assert!(file.steps.iter().all(|s| s.evidence.is_none()));
    assert!(file.verdict.is_none());
    assert_eq!(
        calls(&h),
        ["unit a", "suite a", "review a 1", "fix", "unit b"]
    );
    assert!(h.host.published.is_empty());
    assert!(h.resume(&f, skip("unit")).is_err());
    assert_eq!(
        read_json(&h.context.layout.run_json())["steps"][0]["status"],
        "failed"
    );
    fs::remove_file(h.home().join("fail-b")).unwrap();
    h.host.confirm = true;
    let waiting = h.resume(&f, rerun("unit")).unwrap();
    assert_eq!(waiting.state, RunState::WaitingHuman, "{waiting:?}");
    assert_eq!(&calls(&h)[5..], ["unit b", "suite b", "review b 2"]);
    let path = h.context.layout.run_json();
    let original = read_json(&path);
    for field in ["evidence", "exit", "status"] {
        let mut bad = original.clone();
        bad["steps"][0][field] = if field == "status" {
            json!("skipped")
        } else {
            Value::Null
        };
        fs::write(&path, bad.to_string()).unwrap();
        assert!(h.resume(&f, Resume::default()).is_err(), "{field}");
        assert!(h.host.published.is_empty());
    }
    fs::write(&path, original.to_string()).unwrap();
    assert_eq!(
        h.resume(&f, Resume::default()).unwrap().state,
        RunState::Completed
    );
    assert_eq!(h.host.published, [h.host.plans[1].id.clone()]);
}

#[test]
fn strict_old_verdict_cannot_auto_pass_even_when_the_slot_matches() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    reviewer(&h, "approved\n");
    f.steps[2].review_loop.as_mut().unwrap().review.run =
        Some("sh {{ home }}/review.sh {{ review.round }} {{ review.verdict_path }} {{ review.findings }}".into());
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked, "{file:?}");
    assert_eq!(file.steps[2].reason.as_deref(), Some("verdict_missing"));
    assert!(h.resume(&f, skip("review")).is_err());
    assert!(h.host.published.is_empty());
    let mut ordinary = Harness::new();
    reviewer(&ordinary, "approved\n");
    assert_eq!(
        ordinary
            .start_with(&review_flow(json!({})), with_session())
            .unwrap()
            .state,
        RunState::Completed
    );
}

#[test]
fn strict_dirty_step_keeps_the_signal_even_after_rewind() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    f.steps[1].run = Some("echo changed > file; kill -TERM $$".into());
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.cursor.name, "unit");
    let run = read_json(&h.context.layout.run_json());
    assert_eq!(run["steps"][1]["reason"], "candidate_changed");
    assert!(run["steps"][1]["exit"].is_null());
    assert_eq!(run["steps"][1]["signal"], libc::SIGTERM);
    let last = run["transitions"].as_array().unwrap().last().unwrap();
    assert_eq!(last["step"], "02-suite");
    assert!(last["summary"].as_str().unwrap().contains("signal 15"));
    assert!(
        last["summary"]
            .as_str()
            .unwrap()
            .contains("$STRATA_FLOW_OUTPUT_DIR")
    );
    assert!(h.host.published.is_empty());
}

#[test]
fn strict_input_writes_discard_test_and_review_results_and_rebuild() {
    for flag in ["mutate", "mutate-review"] {
        let mut h = Harness::new();
        let f = strict_flow(&h);
        touch(&h, flag);
        let file = h.start_with(&f, with_session()).unwrap();
        assert_eq!(file.state, RunState::Parked, "{file:?}");
        assert_eq!(h.host.plans.len(), 2);
        assert_eq!(file.cursor.name, "unit");
        assert!(file.steps.iter().all(|s| s.evidence.is_none()));
        assert!(file.verdict.is_none());
        assert_eq!(
            file.steps.last().unwrap().reason.as_deref(),
            Some("candidate_changed")
        );
        assert_eq!(
            fs::read_to_string(h.host.workspace.join("file")).unwrap(),
            "a"
        );
        assert!(h.host.published.is_empty());
        fs::remove_file(h.home().join(flag)).unwrap();
        let file = h.resume(&f, Resume::default()).unwrap();
        assert_eq!(file.state, RunState::Completed, "{file:?}");
        assert_eq!(h.host.published, [h.host.plans[1].id.clone()]);
        assert!(calls(&h).ends_with(&["unit a".into(), "suite a".into(), "review a 1".into()]));
    }
}

#[test]
fn strict_resume_checks_the_original_request_verdict_and_all_saved_dimensions() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    touch(&h, "fix");
    h.host.confirm = true;
    let waiting = h.start_with(&f, with_session()).unwrap();
    assert_eq!(waiting.state, RunState::WaitingHuman);
    assert!(h.resume(&f, skip("publish")).is_err());
    let state = h.context.layout.run_json();
    let saved = read_json(&state);
    let dir = review_dir(&h, "r2-code");
    let verdict = dir.join("verdict.json");
    let a = read_json(&review_dir(&h, "r1-code").join("verdict.json"));
    let b = read_json(&verdict);
    let changed = [
        ("/run_id", json!("r-bbcdefgh23")),
        ("/scope", json!("other")),
        ("/round", json!(1)),
        ("/version/plan_id", a["version"]["plan_id"].clone()),
        ("/version/repos/hub/tree", json!("a".repeat(40))),
        ("/version/repos/hub/base_tree", json!("c".repeat(40))),
        ("/version/inputs", json!("a".repeat(64))),
        ("/version", a["version"].clone()),
    ];
    for (path, replacement) in changed {
        for prefix in ["/evidence", "/steps/0/evidence", "/steps/2/evidence"] {
            let mut bad = saved.clone();
            *bad.pointer_mut(&format!("{prefix}{path}")).unwrap() = replacement.clone();
            fs::write(&state, bad.to_string()).unwrap();
            for option in [Resume::default(), rerun("publish"), skip("publish")] {
                assert!(h.resume(&f, option).is_err(), "{prefix}{path}");
            }
        }
        for document in [dir.join("request.json"), verdict.clone()] {
            let original = read_json(&document);
            let mut bad = original.clone();
            *bad.pointer_mut(path).unwrap() = replacement.clone();
            fs::write(&document, bad.to_string()).unwrap();
            for option in [Resume::default(), rerun("publish")] {
                fs::write(&state, saved.to_string()).unwrap();
                let stopped = h.resume(&f, option).unwrap();
                assert_eq!(stopped.state, RunState::Parked, "{path} {document:?}");
                assert!(h.host.published.is_empty());
            }
            fs::write(document, original.to_string()).unwrap();
        }
    }
    fs::write(&state, saved.to_string()).unwrap();
    let mut old = b.clone();
    old.as_object_mut().unwrap().remove("version");
    old["schema_version"] = json!(1);
    fs::write(&verdict, old.to_string()).unwrap();
    assert_eq!(
        h.resume(&f, Resume::default()).unwrap().state,
        RunState::Parked
    );
    assert!(h.host.published.is_empty());
    fs::write(&state, saved.to_string()).unwrap();
    fs::write(&verdict, b.to_string()).unwrap();
    assert_eq!(
        h.resume(&f, rerun("publish")).unwrap().state,
        RunState::Completed
    );
    assert_eq!(h.host.published, [h.host.plans[1].id.clone()]);
}

#[test]
fn strict_blocked_review_on_a_human_edit_restarts_the_tests_in_the_same_round() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    touch(&h, "blocked");
    let waiting = h.start_with(&f, with_session()).unwrap();
    assert_eq!(waiting.wait.unwrap().reason, Reason::ReviewBlocked);
    fs::write(h.host.workspace.join("file"), "b").unwrap();
    fs::remove_file(h.home().join("blocked")).unwrap();
    let done = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(done.state, RunState::Completed, "{done:?}");
    assert_eq!(
        calls(&h),
        [
            "unit a",
            "suite a",
            "review a 1",
            "unit b",
            "suite b",
            "review b 1"
        ]
    );
    assert_eq!(h.host.published, [h.host.plans[1].id.clone()]);
}

#[test]
fn strict_publication_rechecks_the_plan_and_export_after_the_human_wait() {
    for what in ["source", "inputs", "plan"] {
        let mut h = Harness::new();
        let f = strict_flow(&h);
        h.host.confirm = true;
        let waiting = h.start_with(&f, with_session()).unwrap();
        assert_eq!(waiting.wait.unwrap().reason, Reason::NotTty);
        let version = waiting.evidence.unwrap().version;
        match what {
            "source" => fs::write(h.host.workspace.join("file"), "b").unwrap(),
            "inputs" => fs::write(
                h.context
                    .layout
                    .flow()
                    .join(version.plan_id.as_str())
                    .join("inputs/src/hub/file"),
                "b",
            )
            .unwrap(),
            _ => {
                h.host.plans[0].repos.get_mut(&hub()).unwrap().tree =
                    "b".repeat(40).try_into().unwrap()
            }
        }
        let result = h.resume(&f, Resume::default()).unwrap();
        assert_eq!(result.state, RunState::Parked, "{what} {result:?}");
        assert!(h.host.published.is_empty());
    }
}

#[test]
fn strict_round_limits_hold_across_a_fix_and_a_manual_recovery() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    touch(&h, "fix");
    f.steps[2].review_loop.as_mut().unwrap().fix.run = Some("echo fix >> {{ home }}/calls".into());
    let exhausted = h.start_with(&f, with_session()).unwrap();
    assert_eq!(exhausted.state, RunState::Parked);
    assert_eq!(exhausted.cursor.review_round, Some(2));
    assert_eq!(
        exhausted.transitions.last().unwrap().reason,
        Some(Reason::ReviewRoundsExhausted)
    );
    assert_ne!(h.host.plans[0].id, h.host.plans[1].id);
    assert!(h.host.published.is_empty());
    fs::write(h.host.workspace.join("file"), "b").unwrap();
    let done = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(done.state, RunState::Completed, "{done:?}");
    assert_eq!(done.evidence.unwrap().round, 2);
    assert_eq!(h.host.published, [h.host.plans[2].id.clone()]);
    assert_eq!(calls(&h).iter().filter(|v| *v == "fix").count(), 1);
}

#[test]
fn strict_interrupted_test_needs_a_rerun_and_cannot_be_skipped() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    f.steps[0].run = Some(
        "if test ! -e {{ home }}/started; then touch {{ home }}/started; exec sleep 20; fi".into(),
    );
    let interrupt = h.interrupt.clone();
    let marker = h.home().join("started");
    let setter = std::thread::spawn(move || {
        for _ in 0..500 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        interrupt.store(true, Ordering::SeqCst);
    });
    let file = h.start_with(&f, with_session()).unwrap();
    setter.join().unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert_eq!(file.cursor.phase, Phase::Running);
    assert!(file.steps[0].evidence.is_none());
    h.interrupt.store(false, Ordering::SeqCst);
    assert!(h.resume(&f, Resume::default()).is_err());
    assert!(h.resume(&f, skip("unit")).is_err());
    let result = h.resume(&f, rerun("unit")).unwrap();
    assert_eq!(result.state, RunState::Completed, "{result:?}");
    assert_eq!(result.steps[0].attempts, 2);
    assert_eq!(h.host.published, [h.host.plans[0].id.clone()]);
}

#[test]
fn strict_lost_publish_reply_recovers_the_claim_without_another_delivery() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    h.host.unknown_after_commit = true;
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::WaitingHuman, "{file:?}");
    assert_eq!(file.wait.unwrap().reason, Reason::OutcomeUnknown);
    assert!(h.resume(&f, Resume::default()).is_err());
    assert!(h.resume(&f, skip("publish")).is_err());
    assert_eq!(
        h.resume(&f, rerun("publish")).unwrap().state,
        RunState::Completed
    );
    assert_eq!(h.host.published, [h.host.plans[0].id.clone()]);
}

#[test]
fn strict_partial_fix_before_a_failed_exit_still_consumes_one_round() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    touch(&h, "fix");
    f.steps[2].review_loop.as_mut().unwrap().fix.run =
        Some("echo fix >> {{ home }}/calls && echo b > file && exit 1".into());
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Parked);
    assert!(h.host.published.is_empty());
    let done = h.resume(&f, rerun("review")).unwrap();
    assert_eq!(done.state, RunState::Completed, "{done:?}");
    assert_eq!(done.evidence.unwrap().round, 2);
    assert_eq!(
        calls(&h),
        [
            "unit a",
            "suite a",
            "review a 1",
            "fix",
            "unit b",
            "suite b",
            "review b 2"
        ]
    );
}

#[test]
fn strict_source_change_during_review_cannot_launch_a_stale_fixer() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    touch(&h, "fix");
    touch(&h, "concurrent-edit");
    let stopped = h.start_with(&f, with_session()).unwrap();
    assert_eq!(stopped.state, RunState::Parked);
    assert_eq!(stopped.steps[2].reason.as_deref(), Some("plan_invalid"));
    assert_eq!(calls(&h), ["unit a", "suite a", "review a 1"]);
    assert!(h.host.published.is_empty());
    let done = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(done.state, RunState::Completed, "{done:?}");
    assert_eq!(
        calls(&h),
        [
            "unit a",
            "suite a",
            "review a 1",
            "unit b",
            "suite b",
            "review b 2"
        ]
    );
}

#[test]
fn strict_incomplete_delivery_never_prepares_a_replacement_after_input_loss() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    h.host.confirm = true;
    let waiting = h.start_with(&f, with_session()).unwrap();
    let e = waiting.evidence.unwrap();
    h.host.plans[0].state = crate::runner::PlanState::Partial;
    let input = h
        .context
        .layout
        .flow()
        .join(e.version.plan_id.as_str())
        .join("inputs/src/hub/file");
    fs::remove_file(input).unwrap();
    let stopped = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(stopped.state, RunState::Parked);
    assert_eq!(stopped.evidence.as_ref(), Some(&e));
    assert_eq!(stopped.cursor.name, "publish");
    let notice = h.notifier.sent.last().unwrap();
    let d = notice.diagnostics.as_ref().unwrap();
    assert_eq!(d.changed_paths, ["src/hub/file"]);
    assert_eq!(d.plan_id.as_ref(), Some(&e.version.plan_id));
    assert!(notice.summary.as_deref().unwrap().contains("src/hub/file"));
    assert_eq!(h.host.plans.len(), 1);
    assert!(h.host.published.is_empty());
}

#[test]
fn strict_unknown_command_preserves_the_inspection_gate_before_rebuilding() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    let unknown = crate::tests::fixture::envelope("Unknown", None, None);
    f.steps[0].env.insert("OUTPUT_NAME".into(), "file".into());
    f.steps[0].run = Some(format!(
        "echo dirty > \"$OUTPUT_NAME\"; echo '{unknown}'; exit 1"
    ));
    let stopped = h.start_with(&f, with_session()).unwrap();
    assert_eq!(stopped.wait.unwrap().reason, Reason::OutcomeUnknown);
    assert_eq!(h.host.plans.len(), 1);
    assert!(stopped.steps[0].evidence.is_none());
    assert!(h.resume(&f, skip("unit")).is_err());
    let rebuilt = h.resume(&f, rerun("unit")).unwrap();
    assert_eq!(rebuilt.state, RunState::Parked);
    assert_eq!(
        rebuilt.steps[0].reason.as_deref(),
        Some("candidate_changed")
    );
    // Drift was checked before preparing another child on resume. Its
    // environment still has to be masked in the saved transition.
    let notice = h.notifier.sent.last().unwrap();
    assert_eq!(
        notice.diagnostics.as_ref().unwrap().changed_paths,
        ["[redacted]"]
    );
    assert!(!notice.summary.as_deref().unwrap().contains("src/hub/file"));
    assert_eq!(h.host.plans.len(), 2);
    assert!(h.host.published.is_empty());
}

#[test]
fn resumed_drift_cannot_disclose_a_previous_process_environment_value() {
    for replacement in [None, Some("different")] {
        let mut h = Harness::new();
        let mut f = strict_flow(&h);
        let unknown = crate::tests::fixture::envelope("Unknown", None, None);
        h.host.env.insert("PRIVATE_NAME".into(), "file".into());
        f.steps[0]
            .env
            .insert("OUTPUT_NAME".into(), "${PRIVATE_NAME}".into());
        f.steps[0].run = Some(format!(
            "echo dirty > \"$OUTPUT_NAME\"; echo '{unknown}'; exit 1"
        ));
        let stopped = h.start_with(&f, with_session()).unwrap();
        assert_eq!(stopped.wait.unwrap().reason, Reason::OutcomeUnknown);
        h.host.env.clear();
        if let Some(value) = replacement {
            h.host.env.insert("PRIVATE_NAME".into(), value.into());
        }
        let rebuilt = h.resume(&f, rerun("unit")).unwrap();
        assert_eq!(rebuilt.state, RunState::Parked);
        let notice = h.notifier.sent.last().unwrap();
        let d = notice.diagnostics.as_ref().unwrap();
        assert_eq!(d.changed_path_count, Some(1));
        assert_eq!(d.changed_paths, ["[redacted]"]);
        assert!(
            !json!(rebuilt.transitions)
                .to_string()
                .contains("src/hub/file")
        );
        assert!(h.host.published.is_empty());
    }
}

#[test]
fn strict_no_commit_is_not_a_passing_test_after_a_human_wait() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    let reply = |code: &str| {
        format!(
            "echo '{}'; exit 1",
            crate::tests::fixture::envelope(code, None, None)
        )
    };
    h.script("test", &reply("NotTty"));
    let stopped = h.start_with(&f, with_session()).unwrap();
    assert_eq!(stopped.wait.unwrap().reason, Reason::NotTty);
    h.script("test", &reply("NoCommit"));
    let failed = h.resume(&f, Resume::default()).unwrap();
    assert_eq!(failed.state, RunState::Parked);
    assert_eq!(failed.cursor.name, "unit");
    assert_eq!(failed.steps[0].exit, Some(1));
    assert!(failed.steps[0].evidence.is_none());
    assert!(h.host.published.is_empty());
}

// ---- read-only inspection after a strict flow -----------------------------

/// Supply the files that the CLI writes before starting the runner.
fn freeze_for_inspection(h: &Harness, f: &crate::Flow) {
    use crate::cutoff::Clock;
    use strata_handoff::{CreatedBy, Manifest, Retention, Timestamp, Workspace};

    let layout = &h.context.layout;
    let now = Timestamp(h.clock.now());
    let manifest = Manifest {
        schema_version: strata_handoff::SCHEMA_VERSION,
        run_id: layout.run_id().clone(),
        created: now,
        updated: now,
        created_by: CreatedBy {
            agent: None,
            pid: std::process::id(),
        },
        flow: Some(f.name.clone()),
        session: Some(session()),
        ticket: None,
        repos: f
            .strict_publish
            .as_ref()
            .unwrap()
            .paths
            .keys()
            .map(|name| {
                (
                    name.clone(),
                    Workspace {
                        workspace: h.host.workspace.clone(),
                    },
                )
            })
            .collect(),
        root: layout.run_dir().to_owned(),
        state: strata_handoff::RunState::Open,
        closed_at: None,
        session_gone_at: None,
        retention: Retention { keep_days: 14 },
        steps: vec![],
        reviews: vec![],
    };
    layout.create_manifest(&manifest).unwrap();
    crate::run::freeze(layout, f).unwrap();
}

fn inspect(h: &Harness) -> crate::Result<Option<crate::runner::CompletedStrict>> {
    crate::runner::completed_strict(
        h.home(),
        h.context.layout.run_id(),
        &session(),
        &h.host.plans.last().unwrap().id,
    )
}

#[test]
fn completed_strict_reads_only_the_final_round_after_a_tail_without_mutating_the_run() {
    use std::os::unix::fs::MetadataExt;

    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    let strict = f.strict_publish.as_mut().unwrap();
    strict.paths.insert(
        "api".to_owned().try_into().unwrap(),
        strict.paths[&hub()].clone(),
    );
    f.steps
        .push(serde_json::from_value(json!({"name":"tail", "run":"true"})).unwrap());
    touch(&h, "fix");
    h.notifier.fail = true;
    freeze_for_inspection(&h, &f);
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(file.cursor.review_round, None);
    assert_eq!(file.cursor.name, "tail");
    let e = file.evidence.unwrap();
    assert_eq!(e.round, 2);
    let layout = &h.context.layout;
    let review = layout.review(e.round, &e.scope).unwrap();
    let stale =
        crate::runner::completed_strict(h.home(), layout.run_id(), &session(), &h.host.plans[0].id)
            .unwrap();
    assert!(stale.is_none());
    // The records must suffice after the exports and the session disappear.
    fs::remove_dir_all(layout.flow().join(e.version.plan_id.as_str())).unwrap();
    fs::remove_dir_all(&h.host.workspace).unwrap();
    fs::remove_file(review.findings()).unwrap();
    let paths = [
        layout.run_lock(),
        layout.lock(),
        layout.run_json(),
        layout.manifest(),
        crate::run::resolved_path(layout),
        review.request(),
        review.verdict(),
    ];
    let snapshot = || {
        paths.each_ref().map(|p| {
            let m = fs::metadata(p).unwrap();
            (
                m.ino(),
                m.mode(),
                m.modified().unwrap(),
                fs::read(p).unwrap(),
            )
        })
    };
    let before = snapshot();
    let proof = inspect(&h).unwrap().unwrap();
    assert_eq!(proof.session, session());
    assert_eq!(proof.evidence, e);
    assert_eq!(proof.paths, f.strict_publish.unwrap().paths);
    assert_eq!(proof.completed_at, file.transitions.last().unwrap().at.0);
    for path in [layout.run_lock(), layout.lock()] {
        let held = fs::File::open(path).unwrap();
        held.try_lock().unwrap();
        assert_eq!(inspect(&h).err().unwrap().code, strata_types::Code::Busy);
    }
    assert!(snapshot() == before);
    assert_eq!(h.host.published, [h.host.plans[1].id.clone()]);
}

#[test]
fn completed_strict_rejects_a_failed_tail_even_with_a_closed_manifest() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    f.steps.push(
        serde_json::from_value(json!({
            "name":"tail","run":"exit 9","error_policy":"abort"
        }))
        .unwrap(),
    );
    freeze_for_inspection(&h, &f);
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.steps[3].reason.as_deref(), Some("plan_done"));
    assert_eq!(file.state, RunState::Failed);
    assert_eq!(h.host.published.len(), 1);
    h.context
        .layout
        .update_manifest(|m| {
            m.state = strata_handoff::RunState::Closed;
            m.closed_at = Some(m.updated);
            Ok(())
        })
        .unwrap();
    assert!(inspect(&h).unwrap().is_none());
}

#[test]
fn completed_strict_cannot_recover_an_approval_overwritten_by_a_tail_verdict() {
    let mut h = Harness::new();
    let mut f = strict_flow(&h);
    let step = json!({
        "schema_version":1, "run_id":RUN_ID, "kind":"step",
        "step":{"index":5,"name":"tail"}, "status":"ok", "summary":"finished",
        "output":"output.md", "artifacts":[], "next":null, "created":"2026-12-18T10:00:00Z"
    });
    h.script(
        "tail",
        &format!(r#"printf '%s' '{step}' > "$STRATA_STEP_DIR/verdict.json""#),
    );
    f.steps
        .push(serde_json::from_value(scripted("tail", json!({}))).unwrap());
    freeze_for_inspection(&h, &f);
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(
        serde_json::from_str::<Value>(&file.verdict.unwrap()).unwrap(),
        step
    );
    let review = h.context.layout.review(1, "code").unwrap();
    assert_eq!(read_json(&review.verdict())["status"], "approved");
    assert_eq!(inspect(&h).err().unwrap().code, strata_types::Code::Corrupt);
}

#[test]
fn completed_strict_requires_zero_blockers_without_changing_the_live_gate() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    let script = h.home().join("strict-review.sh");
    let body = fs::read_to_string(&script).unwrap();
    fs::write(script, body.replace(r#""blocking":0"#, r#""blocking":1"#)).unwrap();
    freeze_for_inspection(&h, &f);
    let file = h.start_with(&f, with_session()).unwrap();
    assert_eq!(file.state, RunState::Completed);
    assert_eq!(h.host.published.len(), 1);
    assert_eq!(inspect(&h).err().unwrap().code, strata_types::Code::Corrupt);
}

#[test]
fn completed_strict_waits_for_lost_reply_recovery_and_never_redelivers() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    freeze_for_inspection(&h, &f);
    h.host.unknown_after_commit = true;
    let waiting = h.start_with(&f, with_session()).unwrap();
    assert_eq!(waiting.wait.unwrap().reason, Reason::OutcomeUnknown);
    assert_eq!(inspect(&h).err().unwrap().code, strata_types::Code::Busy);
    let done = h.resume(&f, rerun("publish")).unwrap();
    assert_eq!(done.state, RunState::Completed);
    assert_eq!(
        inspect(&h).unwrap().unwrap().evidence,
        done.evidence.unwrap()
    );
    assert_eq!(h.host.published, [h.host.plans[0].id.clone()]);
}

/// Start from a run the real gate accepted. Change one field at a time,
/// then restore the source and require a successful read.
fn reject_edits(h: &Harness, path: &std::path::Path, edits: &[(&str, Value)]) {
    let original = fs::read(path).unwrap();
    for (pointer, value) in edits {
        let mut bad: Value = serde_json::from_slice(&original).unwrap();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let field = &mut bad.pointer_mut(parent).unwrap()[key];
        assert_ne!(field, value, "{pointer}");
        *field = value.clone();
        fs::write(path, bad.to_string()).unwrap();
        assert!(inspect(h).is_err(), "{pointer}");
    }
    fs::write(path, original).unwrap();
    assert!(inspect(h).unwrap().is_some());
}

#[test]
fn completed_strict_checks_identity_definition_and_each_protected_result() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    freeze_for_inspection(&h, &f);
    let done = h.start_with(&f, with_session()).unwrap();
    assert_eq!(done.state, RunState::Completed);
    let layout = &h.context.layout;
    let other = "s-aaaaaaaa".to_owned().try_into().unwrap();
    let plan = &h.host.plans[0].id;
    assert!(crate::runner::completed_strict(h.home(), layout.run_id(), &other, plan).is_err());
    reject_edits(
        &h,
        &layout.manifest(),
        &[
            ("/flow", json!("other")),
            ("/session", json!(other)),
            ("/run_id", json!("r-bbcdefgh23")),
            ("/root", json!(h.home().join("other/handoff").join(RUN_ID))),
        ],
    );
    reject_edits(
        &h,
        &crate::run::resolved_path(layout),
        &[
            ("/name", json!("other")),
            ("/schema_version", json!(2)),
            ("/strict_publish", Value::Null),
            ("/strict_publish/tests", json!(["suite", "unit"])),
            ("/strict_publish/paths/hub", json!(["file", "file"])),
            ("/strict_publish/paths/other", json!(["file"])),
            ("/steps/0/after_human", json!("assume_done")),
            ("/steps/1/when", json!("false")),
            ("/steps/2/review_loop/scope", json!("other")),
            ("/steps/2/review_loop/max_rounds", json!(6)),
            ("/steps/3/gate", json!("deps")),
        ],
    );
    reject_edits(
        &h,
        &layout.run_json(),
        &[
            ("/schema_version", json!(1)),
            ("/run_id", json!("r-bbcdefgh23")),
            ("/session", json!(other)),
            ("/flow", json!("other")),
            ("/cursor/step", json!(3)),
            ("/cursor/name", json!("review")),
            ("/cursor/attempt", json!(9)),
            ("/cursor/phase", json!("pending")),
            ("/cursor/review_round", json!(2)),
            ("/cursor/pgid", json!(123)),
            ("/transitions/1/from", json!("parked")),
            ("/transitions/1/event", json!("flow.failed")),
            ("/skip", json!(["suite"])),
            ("/steps/0/exit", json!(1)),
            ("/steps/1/exit", Value::Null),
            ("/steps/0/started", Value::Null),
            ("/steps/1/attempts", json!(0)),
            ("/steps/1/reason", json!("assumed_done")),
            ("/steps/1/status", json!("skipped")),
            ("/steps/2/reason", json!("verified")),
            ("/steps/2/status", json!("blocked")),
            ("/steps/3/reason", Value::Null),
            ("/steps/3/status", json!("failed")),
        ],
    );
    for index in 0..4 {
        let evidence = format!("/steps/{index}/evidence");
        reject_edits(
            &h,
            &layout.run_json(),
            &[
                (&evidence, Value::Null),
                (&format!("{evidence}/round"), json!(2)),
                (&format!("{evidence}/version/inputs"), json!("c".repeat(64))),
            ],
        );
    }
}

#[test]
fn completed_strict_matches_the_exact_request_and_saved_versioned_approval() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    touch(&h, "fix");
    freeze_for_inspection(&h, &f);
    assert_eq!(
        h.start_with(&f, with_session()).unwrap().state,
        RunState::Completed
    );
    let layout = &h.context.layout;
    let slot = layout.review(2, "code").unwrap();
    for path in [slot.request(), slot.verdict()] {
        reject_edits(
            &h,
            &path,
            &[
                ("/round", json!(1)),
                ("/scope", json!("other")),
                ("/run_id", json!("r-bbcdefgh23")),
                ("/version/plan_id", json!(h.host.plans[0].id)),
                ("/version/inputs", json!("c".repeat(64))),
                ("/version/repos/hub/tree", json!("a".repeat(40))),
                ("/version/repos/hub/base_tree", json!("c".repeat(40))),
                (
                    "/version/repos/other",
                    read_json(&path)["version"]["repos"]["hub"].clone(),
                ),
            ],
        );
        let original = fs::read(&path).unwrap();
        let mut standalone = read_json(&path);
        standalone["schema_version"] = json!(1);
        standalone.as_object_mut().unwrap().remove("version");
        fs::write(&path, standalone.to_string()).unwrap();
        assert!(inspect(&h).is_err());
        fs::write(&path, original).unwrap();
    }
    reject_edits(
        &h,
        &slot.request(),
        &[
            ("/target/session", json!("s-aaaaaaaa")),
            ("/target/repos/hub/workspace", json!(h.host.workspace)),
            ("/target/diff_hint", json!("other")),
        ],
    );
    reject_edits(
        &h,
        &slot.verdict(),
        &[
            ("/summary", json!("another approval")),
            ("/status", json!("changes_requested")),
            ("/blocking", json!(1)),
        ],
    );
    reject_edits(
        &h,
        &layout.run_json(),
        &[("/verdict", Value::Null), ("/verdict", json!("{}"))],
    );
    fs::remove_file(slot.request()).unwrap();
    assert!(inspect(&h).is_err(), "standalone approval");
}

#[test]
fn completed_strict_discards_torn_files_without_exposing_their_contents() {
    let mut h = Harness::new();
    let f = strict_flow(&h);
    freeze_for_inspection(&h, &f);
    let done = h.start_with(&f, with_session()).unwrap();
    assert_eq!(done.state, RunState::Completed);
    let layout = &h.context.layout;
    let slot = layout.review(1, "code").unwrap();
    for path in [
        layout.run_json(),
        layout.manifest(),
        crate::run::resolved_path(layout),
        slot.request(),
        slot.verdict(),
    ] {
        let original = fs::read(&path).unwrap();
        fs::write(
            &path,
            br#"{"schema_version":2,"private-marker":"unfinished"#,
        )
        .unwrap();
        let err = inspect(&h).err().unwrap();
        assert!(!format!("{err:?}").contains("private-marker"));
        assert!(!format!("{err:?}").contains(h.home().to_str().unwrap()));
        fs::remove_file(&path).unwrap();
        assert_eq!(
            inspect(&h).err().unwrap().code,
            strata_types::Code::NoSuchPath
        );
        assert!(!path.exists());
        fs::write(path, original).unwrap();
        assert!(inspect(&h).unwrap().is_some());
    }
}
