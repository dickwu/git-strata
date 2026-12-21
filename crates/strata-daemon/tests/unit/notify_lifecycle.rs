//! Proposal lifecycle webhooks: approved, rejected (superseded) and applied.

use super::*;
use proposals::Scanner;
use strata_store::{NewProposal, ProposalDecision};
use strata_types::{CommitOid, DepsSetId, ProposalId, TreeOid};
use support::repo_name;

const APPROVED: &str = "deps.proposal_approved";
const REJECTED: &str = "deps.proposal_rejected";
const APPLIED: &str = "deps.proposal_applied";

fn fixture(events: &[&str]) -> Fixture {
    let mut f = Fixture::new(&["bot", "ops", "default"], &[]);
    for hook in ["bot", "ops"] {
        f.fx.config.webhooks.get_mut(&name(hook)).unwrap().events =
            events.iter().map(|e| e.to_string()).collect();
    }
    f
}

fn proposal(to: char) -> NewProposal {
    NewProposal {
        repo: repo_name("tool"),
        origin: None,
        from: DepsSetId::try_from("1".repeat(64)).unwrap(),
        from_inputs: "2".repeat(64),
        to: DepsSetId::try_from(to.to_string().repeat(64)).unwrap(),
        to_inputs: "4".repeat(64),
        tree: Some(TreeOid::try_from("a".repeat(40)).unwrap()),
        head: Some(CommitOid::try_from("b".repeat(40)).unwrap()),
        from_head: None,
    }
}

fn record(core: &Core, new: &NewProposal, replaces: Option<ProposalId>) -> ProposalId {
    core.store
        .record_proposal(new, replaces, core.notify.now())
        .unwrap()
        .unwrap()
}

fn apply(core: &Core, id: ProposalId) {
    assert!(
        core.store
            .decide_proposal(id, ProposalDecision::Applied, core.notify.now())
            .unwrap()
    );
}

fn scan(core: &Core) {
    Scanner::default().poll(core, &|| false, Instant::now());
}

fn drain(core: &Core) {
    while tick(core) {}
}

/// (event, event_id) of every recorded POST, in order.
fn sent(f: &Fixture) -> Vec<(String, String)> {
    f.transport
        .requests()
        .into_iter()
        .map(|r| (r.event, r.event_id))
        .collect()
}

fn both(event: &str, id: ProposalId) -> [(String, String); 2] {
    let kind = event.rsplit('_').next().unwrap();
    [
        (event.to_owned(), format!("deps-{kind}-tool-{id}")),
        (event.to_owned(), format!("deps-{kind}-tool-{id}")),
    ]
}

#[test]
fn lifecycle_first_scan_baselines_history_then_reports_new_transitions_once() {
    let mut f = fixture(&[APPROVED, REJECTED, APPLIED]);
    let core = f.core();
    // History from before the upgrade: applied and superseded rows.
    let old_applied = record(&core, &proposal('3'), None);
    apply(&core, old_applied);
    let old_pending = record(&core, &proposal('5'), None);
    let old_superseded = record(&core, &proposal('6'), Some(old_pending));
    assert_eq!(old_superseded.get(), old_pending.get() + 1);
    scan(&core);
    drain(&core);
    assert!(sent(&f).is_empty());
    assert_eq!(
        core.notify.lock().cursor("deps-life:tool:baseline"),
        Some(1)
    );
    assert_eq!(
        core.notify
            .lock()
            .cursor(&format!("deps-life:p:{old_applied}")),
        Some(2)
    );
    assert_eq!(
        core.notify
            .lock()
            .cursor(&format!("deps-life:p:{old_pending}")),
        Some(3)
    );

    // Approve (manual apply) of the surviving proposal.
    apply(&core, old_superseded);
    // A newer proposal replaces a pending one: rejected.
    let pending = record(&core, &proposal('7'), None);
    let newest = record(&core, &proposal('8'), Some(pending));
    scan(&core);
    drain(&core);
    let mut expect = Vec::new();
    expect.extend(both(APPROVED, old_superseded));
    expect.extend(both(APPLIED, old_superseded));
    expect.extend(both(REJECTED, pending));
    assert_eq!(sent(&f), expect);

    // Payload fields.
    let requests = f.transport.requests();
    let at = serde_rfc3339::format(&f.clock.now()).unwrap();
    let body = |i: usize| serde_json::from_str::<Value>(&requests[i].body).unwrap();
    let envelope = |event: &str, id: &str, summary: String, state: &str, proposal: u64| {
        json!({
            "schema_version":1, "event":event, "event_id":id, "timestamp":at,
            "run_id":null,"flow":null,"session":null,"ticket":null,"step":null,"status":null,"reason":null,
            "action_required":null,"verdict":null,"handoff_manifest":null,"summary":summary,
            "proposal_id":proposal, "repo":"tool", "state":state, "mode":"confirm", "origin_session":null
        })
    };
    let a = old_superseded.get();
    assert_eq!(
        body(0),
        envelope(
            APPROVED,
            &format!("deps-approved-tool-{a}"),
            format!("tool: dependency proposal {a} was approved"),
            "applied",
            a
        )
    );
    assert_eq!(
        body(2),
        envelope(
            APPLIED,
            &format!("deps-applied-tool-{a}"),
            format!("tool: dependency proposal {a} was applied"),
            "applied",
            a
        )
    );
    let p = pending.get();
    assert_eq!(
        body(4),
        envelope(
            REJECTED,
            &format!("deps-rejected-tool-{p}"),
            format!(
                "tool: dependency proposal {p} was superseded by proposal {}",
                newest.get()
            ),
            "superseded",
            p
        )
    );

    // Rescans and restarts (after the 24 h dedup window) never repeat.
    for _ in 0..3 {
        scan(&core);
    }
    drain(&core);
    f.clock.advance(TTL);
    core.close().unwrap();
    let core = f.core();
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f).len(), 6);
}

#[test]
fn lifecycle_automatic_apply_reports_applied_without_approved() {
    let mut f = fixture(&[APPROVED, REJECTED, APPLIED]);
    let core = f.core();
    scan(&core);
    let id = record(&core, &proposal('3'), None);
    scan(&core);
    assert!(core.store.auto_applied(id, core.notify.now()).unwrap());
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f), both(APPLIED, id));
    let body: Value = serde_json::from_str(&f.transport.requests()[0].body).unwrap();
    assert_eq!(body["state"], "applied");
    assert_eq!(body["proposal_id"], id.get());
}

#[test]
fn lifecycle_proposal_created_and_resolved_between_scans_is_reported() {
    let mut f = fixture(&[APPROVED, REJECTED, APPLIED]);
    let core = f.core();
    scan(&core);
    let id = record(&core, &proposal('3'), None);
    apply(&core, id);
    scan(&core);
    drain(&core);
    let mut expect = Vec::new();
    expect.extend(both(APPROVED, id));
    expect.extend(both(APPLIED, id));
    assert_eq!(sent(&f), expect);
}

#[test]
fn lifecycle_only_subscribed_events_are_delivered_and_opt_out_gap_is_not_replayed() {
    let mut f = fixture(&[APPLIED]);
    let core = f.core();
    let mut scanner = Scanner::default();
    let now = Instant::now();
    scanner.poll(&core, &|| false, now);
    let id = record(&core, &proposal('3'), None);
    apply(&core, id);
    core.notify.hint_proposals();
    scanner.poll(&core, &|| false, now);
    drain(&core);
    assert_eq!(sent(&f), both(APPLIED, id));

    // Nobody subscribes to lifecycle events: transitions in the gap.
    for hook in ["bot", "ops"] {
        f.fx.config.webhooks.get_mut(&name(hook)).unwrap().events = vec!["flow.failed".into()];
    }
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    core.notify.hint_proposals();
    scanner.poll(&core, &|| false, now);
    let gap = record(&core, &proposal('5'), None);
    apply(&core, gap);
    core.notify.hint_proposals();
    scanner.poll(&core, &|| false, now);

    // Resubscribe to all three, across a restart.
    for hook in ["bot", "ops"] {
        f.fx.config.webhooks.get_mut(&name(hook)).unwrap().events =
            vec![APPROVED.into(), REJECTED.into(), APPLIED.into()];
    }
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    core.close().unwrap();
    let core = f.core();
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f).len(), 2);
    let next = record(&core, &proposal('6'), None);
    let last = record(&core, &proposal('7'), Some(next));
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f)[2..], both(REJECTED, next)[..]);
    let _ = last;
}

#[test]
fn lifecycle_never_subscribed_upgrade_history_is_skipped_on_later_opt_in() {
    let mut f = Fixture::new(&["bot"], &[]);
    let core = f.core();
    let old = record(&core, &proposal('3'), None);
    apply(&core, old);
    scan(&core);
    assert!(!f.path(outbox::FILE).exists());
    f.fx.config.webhooks.get_mut(&name("bot")).unwrap().events =
        vec![APPROVED.into(), REJECTED.into(), APPLIED.into()];
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    scan(&core);
    drain(&core);
    assert!(sent(&f).is_empty());
    let id = record(&core, &proposal('5'), None);
    apply(&core, id);
    scan(&core);
    drain(&core);
    assert_eq!(
        sent(&f),
        [
            (APPROVED.to_owned(), format!("deps-approved-tool-{id}")),
            (APPLIED.to_owned(), format!("deps-applied-tool-{id}")),
        ]
    );
}
