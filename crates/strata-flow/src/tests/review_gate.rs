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
