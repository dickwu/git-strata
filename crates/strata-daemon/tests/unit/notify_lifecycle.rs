//! Proposal lifecycle webhooks: approved, rejected (superseded) and applied.

use super::*;
use proposals::Scanner;
use strata_store::{NewProposal, ProposalDecision, ProposalStatus};
use strata_types::{CommitOid, DepsSetId, ProposalId, SessionId, SyncDeps, TreeOid};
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

/// Proposed before anything landed: no target, so nobody is asked to approve it.
fn draft(core: &Core, session: &str, to: char, replaces: Option<ProposalId>) -> ProposalId {
    let new = NewProposal {
        origin: Some(SessionId::try_from(session.to_owned()).unwrap()),
        tree: None,
        head: None,
        ..proposal(to)
    };
    record(core, &new, replaces)
}

fn status(core: &Core, id: ProposalId) -> ProposalStatus {
    core.store.proposal(id).unwrap().unwrap().status
}

/// The terminal state the scan has recorded for `id`.
fn mark(core: &Core, id: ProposalId) -> Option<u64> {
    core.notify.lock().cursor(&format!("deps-life:p:{id}"))
}

fn subscribe(f: &mut Fixture, core: &Core, events: &[&str]) {
    for hook in ["bot", "ops"] {
        f.fx.config.webhooks.get_mut(&name(hook)).unwrap().events =
            events.iter().map(|e| e.to_string()).collect();
    }
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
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
            "proposal_id":proposal, "repo":"tool", "state":state, "mode":"apply", "origin_session":null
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

#[test]
fn lifecycle_mode_is_the_policy_in_force_for_each_repo() {
    let mut f = fixture(&[APPLIED]);
    let path = f.fx.sb.path("careful");
    fs::create_dir_all(&path).unwrap();
    f.fx.sb.git(&path, &["init", "-q"]);
    let mut careful = f.fx.sb.config(&path);
    careful.sync.deps = SyncDeps::Confirm;
    f.fx.config.repos.insert(repo_name("careful"), careful);
    let core = f.core();
    scan(&core);
    for repo in ["careful", "tool"] {
        let new = NewProposal {
            repo: repo_name(repo),
            ..proposal('3')
        };
        apply(&core, record(&core, &new, None));
    }
    scan(&core);
    drain(&core);
    let sent: Vec<_> = f
        .transport
        .requests()
        .iter()
        .map(|r| {
            let body: Value = serde_json::from_str(&r.body).unwrap();
            (body["repo"].clone(), body["mode"].clone())
        })
        .collect();
    let expect = [
        ("careful", "confirm"),
        ("careful", "confirm"),
        ("tool", "apply"),
        ("tool", "apply"),
    ];
    assert_eq!(sent, expect.map(|(repo, mode)| (json!(repo), json!(mode))));
}

#[test]
fn lifecycle_drafts_nobody_was_asked_to_approve_are_not_rejected() {
    let mut f = fixture(&[APPROVED, REJECTED, APPLIED]);
    let core = f.core();
    scan(&core);
    // One session proposes twice, another proposes the same change, and the
    // first one's change lands: its draft becomes pending and absorbs the other.
    let replaced = draft(&core, "s-aaaaaaaa", '3', None);
    let landed = draft(&core, "s-aaaaaaaa", '5', Some(replaced));
    let absorbed = draft(&core, "s-bbbbbbbb", '5', None);
    let target = proposal('5');
    assert!(
        core.store
            .promote_proposal(
                landed,
                &target.tree.unwrap(),
                &target.head.unwrap(),
                core.notify.now()
            )
            .unwrap()
    );
    assert_eq!(status(&core, landed), ProposalStatus::Pending);
    for id in [replaced, absorbed] {
        assert_eq!(status(&core, id), ProposalStatus::Superseded);
    }
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f), []);
    for id in [replaced, absorbed] {
        assert_eq!(mark(&core, id), Some(3));
    }

    // The landed one was up for approval, so its replacement does reject it.
    record(&core, &proposal('6'), Some(landed));
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f), both(REJECTED, landed));
}

/// The store keeps no approval record: `approved` means that the automatic
/// path did not finish the proposal, not that nobody approved it.
#[test]
fn lifecycle_partial_approval_finished_automatically_reports_applied_only() {
    let mut f = fixture(&[APPROVED, REJECTED, APPLIED]);
    let app = f.fx.sb.init_project("app");
    f.fx.sb.bare_origin(&app);
    let repo = repo_name("app");
    f.fx.config.repos.insert(repo.clone(), f.fx.sb.config(&app));
    let core = f.core_with(vec![Verdict::pass()]);
    let daemon = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&daemon, &trackers);
    let ok = |method: &str, params: Value| {
        let line = json!({"id":1, "method":method, "params":params}).to_string();
        let reply = server.handle(crate::rpc::parse_request(line.as_bytes()).unwrap());
        let reply: Value = serde_json::from_slice(&reply.to_line()).unwrap();
        assert_eq!(reply["ok"], true, "{reply:#}");
        reply["data"].clone()
    };
    let session = || {
        ok("new", json!({"ticket":null, "repos":["app"], "only":true}))["session"]["manifest"]["id"]
            .clone()
    };
    let (approved, other) = (session(), session());
    scan(&core);
    f.fx.sb.commit(
        &app,
        &[("package.json", support::NEW_DEP.as_bytes())],
        "new dependency",
    );
    f.fx.sb.git(&app, &["push", "-q", "origin", "main"]);
    core.gits[&repo].fetch("origin", "main").unwrap();
    crate::main_sync::reconcile(&core, &repo).unwrap();
    let id = core.store.proposals(Some(&repo), true).unwrap()[0].id;

    let reply = ok(
        "deps_approve",
        json!({"proposal":id, "sessions":[approved]}),
    );
    assert_eq!(reply["results"][0]["kind"], "moved", "{reply:#}");
    assert_eq!(status(&core, id), ProposalStatus::Pending);
    scan(&core);
    drain(&core);
    assert_eq!(sent(&f), []);

    let due = SystemTime::now() + Duration::from_secs(3600);
    let moved = crate::handlers::catch_up_pass(&daemon, due);
    assert!(moved.iter().all(|(_, r)| r.is_ok()), "{moved:?}");
    assert_eq!(status(&core, id), ProposalStatus::Applied, "{other} left");
    scan(&core);
    drain(&core);
    let applied = (APPLIED.to_owned(), format!("deps-applied-app-{id}"));
    assert_eq!(sent(&f), [applied.clone(), applied]);
}

#[test]
fn lifecycle_first_scan_syncs_the_whole_baseline_at_once() {
    let mut f = fixture(&[APPLIED]);
    let core = f.core();
    let finished: Vec<_> = ['3', '5', '6', '7']
        .map(|to| {
            let id = record(&core, &proposal(to), None);
            apply(&core, id);
            id
        })
        .into();
    scan(&core);
    for id in finished {
        assert_eq!(mark(&core, id), Some(2));
    }
    // The marks, then the baseline that vouches for them.
    assert_eq!(core.notify.lock().syncs, 2);
}

#[test]
fn lifecycle_scan_yields_to_a_drain_between_proposals_and_resumes() {
    let mut f = fixture(&[APPLIED]);
    let core = f.core();
    let mut scanner = Scanner::default();
    let now = Instant::now();
    scanner.poll(&core, &|| false, now);
    let [first, second] = ['3', '5'].map(|to| {
        let id = record(&core, &proposal(to), None);
        apply(&core, id);
        id
    });
    let prepare = |prepare| {
        let params = crate::rpc::DrainParams::Prepare {
            prepare,
            ttl_s: None,
        };
        core.drain.command(&params, Vec::new, |_| true).unwrap();
    };
    // The drain is asked for while the first proposal is being reported.
    let asked = AtomicBool::new(false);
    core.notify.hint_proposals();
    scanner.poll(
        &core,
        &|| {
            if mark(&core, first).is_some() && !asked.swap(true, Ordering::SeqCst) {
                prepare(true);
            }
            false
        },
        now,
    );
    assert_eq!(mark(&core, first), Some(2));
    assert_eq!(mark(&core, second), None);

    // The scan left a hint, so the rest does not wait for the next interval.
    prepare(false);
    scanner.poll(&core, &|| false, now);
    drain(&core);
    assert_eq!(
        sent(&f),
        [both(APPLIED, first), both(APPLIED, second)].concat()
    );
}

#[test]
fn lifecycle_marks_are_dropped_with_their_proposals() {
    let mut f = fixture(&[APPLIED]);
    // Repo "p" has its markers where the marks are: deps-life:p:baseline.
    let path = f.fx.sb.path("p");
    fs::create_dir_all(&path).unwrap();
    f.fx.sb.git(&path, &["init", "-q"]);
    f.fx.config
        .repos
        .insert(repo_name("p"), f.fx.sb.config(&path));
    let core = f.core();
    // `gone` finished long ago; `kept` belongs to a repo no longer configured.
    let decided = |repo: &str, at: SystemTime| {
        let new = NewProposal {
            repo: repo_name(repo),
            ..proposal('3')
        };
        let id = core.store.record_proposal(&new, None, at).unwrap().unwrap();
        assert!(
            core.store
                .decide_proposal(id, ProposalDecision::Applied, at)
                .unwrap()
        );
        id
    };
    let day = Duration::from_secs(24 * 3600);
    let gone = decided("tool", SystemTime::now() - 30 * day);
    let kept = decided("p", SystemTime::now());
    scan(&core);
    assert_eq!((mark(&core, gone), mark(&core, kept)), (Some(2), Some(2)));
    core.close().unwrap();
    f.fx.config.repos.remove(&repo_name("p"));
    let core = f.core();

    core.store.gc(7 * day).unwrap();
    assert!(core.store.proposal(gone).unwrap().is_none());
    scan(&core);
    assert_eq!((mark(&core, gone), mark(&core, kept)), (None, Some(2)));
    assert_eq!(core.notify.lock().cursor("deps-life:p:baseline"), Some(1));
}

#[test]
fn lifecycle_opt_out_seen_while_the_outbox_is_unavailable_is_remembered() {
    let mut f = fixture(&[APPLIED]);
    let core = f.core();
    let mut scanner = Scanner::default();
    let now = Instant::now();
    scanner.poll(&core, &|| false, now);
    core.notify.lock().unavailable = true;
    subscribe(&mut f, &core, &["flow.failed"]);
    scanner.poll(&core, &|| false, now);
    let gap = record(&core, &proposal('3'), None);
    apply(&core, gap);
    subscribe(&mut f, &core, &[APPLIED]);
    scanner.poll(&core, &|| false, now);
    core.notify.lock().unavailable = false;
    core.notify.hint_proposals();
    scanner.poll(&core, &|| false, now);
    drain(&core);
    assert_eq!(sent(&f), []);
    assert_eq!(mark(&core, gap), Some(2));
}
