//! Real store, in-process handlers, synthetic credentials and recorded POSTs.

use super::*;
use proposals::Scanner;
use strata_store::{DepsOrigin, NewProposal, ProposalDecision};
use strata_types::{
    BaseGen, BaseManifest, CommitOid, DepsSet, DepsSetId, ProposalId, SessionId, SessionManifest,
    TreeOid, WorkspaceState,
};
use support::repo_name;

const EVENT: &str = "deps.proposal_created";

fn fixture() -> Fixture {
    let mut f = Fixture::new(&["bot", "ops", "default"], &[]);
    for hook in ["bot", "ops"] {
        f.fx.config.webhooks.get_mut(&name(hook)).unwrap().events = vec![EVENT.into()];
    }
    f
}

fn proposal(repo: &str) -> NewProposal {
    NewProposal {
        repo: repo_name(repo),
        origin: None,
        from: DepsSetId::try_from("1".repeat(64)).unwrap(),
        from_inputs: "2".repeat(64),
        to: DepsSetId::try_from("3".repeat(64)).unwrap(),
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

fn scan(core: &Core) {
    Scanner::default().poll(core, &|| false, Instant::now());
}

#[test]
fn webhook_first_enable_includes_closed_history_and_replays_per_repo_cursors() {
    let mut f = fixture();
    let long = "a".repeat(80);
    let path = f.fx.sb.path(&long);
    fs::create_dir_all(&path).unwrap();
    f.fx.sb.git(&path, &["init", "-q"]);
    f.fx.config
        .repos
        .insert(repo_name(&long), f.fx.sb.config(&path));
    let core = f.core();
    let old = record(&core, &proposal("tool"), None);
    let closed = record(&core, &proposal(&long), None);
    assert!(
        core.store
            .decide_proposal(closed, ProposalDecision::Applied, f.clock.now())
            .unwrap()
    );
    scan(&core);
    assert!(!tick(&core));
    assert!(!f.path(AUDIT).exists());
    let at = serde_rfc3339::format(&f.clock.now()).unwrap();
    assert_eq!(
        f.lines(outbox::FILE),
        [
            json!({"v":1, "op":"cursor", "at":at, "key":format!("deps:{long}"), "value":closed.get()}),
            json!({"v":1, "op":"cursor", "at":at, "key":"deps:tool", "value":old.get()}),
        ]
    );

    let id = record(&core, &proposal("tool"), Some(old));
    // Reopen both the store and the outbox. Startup must catch up from
    // the durable cursor, not baseline again and lose this proposal.
    core.close().unwrap();
    let mut core = f.core();
    scan(&core);
    let lines = f.lines(outbox::FILE);
    assert_eq!(lines[2]["op"], "put");
    assert_eq!(lines[3]["op"], "put");
    assert_eq!(
        lines[4],
        json!({"v":1, "op":"cursor", "at":at, "key":"deps:tool", "value":id.get()})
    );
    core.notify = Notifier::open(&core.opts);
    scan(&core);
    assert!(tick(&core));
    assert!(tick(&core));
    assert!(!tick(&core));
    f.clock.advance(TTL);
    core.notify = Notifier::open(&core.opts);
    scan(&core);
    assert!(!tick(&core));
    let requests = f.transport.requests();
    assert_eq!(requests.len(), 2);
    for (req, hook) in requests.iter().zip(["bot", "ops"]) {
        assert_eq!(req.hook, hook);
        assert_eq!(req.event, EVENT);
        assert_eq!(req.event_id, format!("deps-tool-{id}"));
        assert!(req.body.len() <= 4095);
        assert_eq!(
            serde_json::from_str::<Value>(&req.body).unwrap(),
            json!({
                "schema_version":1, "event":EVENT, "event_id":req.event_id, "timestamp":at,
                "run_id":null,"flow":null,"session":null,"ticket":null,"step":null,"status":null,"reason":null,
                "action_required":{"gate":"deps_approve","command":format!("git-strata deps approve {id}"),"resume":null,"see":null},
                "verdict":null,"handoff_manifest":null,"summary":format!("tool: dependency proposal {id} is pending approval")
            })
        );
    }
    assert!(
        f.lines(AUDIT)
            .iter()
            .all(|line| line["source"] == "daemon" && line["summary"].is_null())
    );
    assert_eq!(
        f.outcomes(),
        ["queued", "skipped", "queued", "delivered", "delivered"]
    );

    let next = record(&core, &proposal(&long), None);
    scan(&core);
    assert!(tick(&core));
    assert!(tick(&core));
    assert!(!tick(&core));
    let event_id = &f.transport.requests()[2].event_id;
    assert_eq!(event_id.len(), 64);
    assert!(event_id.ends_with(&format!("-{next}")));
}

#[test]
fn webhook_opt_in_reload_and_periodic_fallback_without_hints() {
    let mut f = Fixture::new(&["default", "bot"], &[]);
    let bot = f.fx.config.webhooks.get_mut(&name("bot")).unwrap();
    bot.events = vec![EVENT.into()];
    bot.enabled = false;
    let mut core = f.core();
    let start = Instant::now();
    let mut scanner = Scanner::default();
    let old = record(&core, &proposal("tool"), None);
    scanner.poll(&core, &|| false, start);
    core.notify.hint_proposals();
    scanner.poll(&core, &|| false, start);
    assert!(!core.notify.lock().has_cursors());
    assert!(!f.path(outbox::FILE).exists());
    assert!(!f.path(AUDIT).exists());
    assert!(!tick(&core));

    f.fx.config.webhooks.get_mut(&name("bot")).unwrap().enabled = true;
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    scanner.poll(&core, &|| false, start);
    assert_eq!(core.notify.lock().cursor("deps:tool"), Some(old.get()));
    assert!(!tick(&core));

    let id = record(&core, &proposal("tool"), Some(old));
    let due = start + crate::CATCH_UP_EVERY;
    scanner.poll(&core, &|| false, due - Duration::from_millis(1));
    assert!(!tick(&core));
    scanner.poll(&core, &|| false, due);
    assert!(tick(&core));
    assert_eq!(
        f.transport.requests()[0].event_id,
        format!("deps-tool-{id}")
    );

    let hook = f.fx.config.webhooks.remove(&name("bot")).unwrap();
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    scanner.poll(&core, &|| false, due);
    let gap = record(&core, &proposal("tool"), Some(id));
    core.notify.hint_proposals();
    scanner.poll(&core, &|| false, due);
    assert_eq!(core.notify.lock().cursor("deps:tool"), Some(id.get()));
    core.notify = Notifier::open(&core.opts);
    f.fx.config.webhooks.insert(name("bot"), hook);
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    scan(&core);
    assert_eq!(core.notify.lock().cursor("deps:tool"), Some(gap.get()));
    assert!(!tick(&core));
    assert_eq!(f.transport.requests().len(), 1);
}

#[test]
fn webhook_no_backfill_if_two_reloads_land_during_a_post() {
    let mut f = fixture();
    let core = f.core();
    let mut scanner = Scanner::default();
    let now = Instant::now();
    scanner.poll(&core, &|| false, now);
    // The worker cannot poll the intermediate catalog while inside post().
    let hooks = std::mem::take(&mut f.fx.config.webhooks);
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    let gap = record(&core, &proposal("tool"), None);
    f.fx.config.webhooks = hooks;
    f.fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    scanner.poll(&core, &|| false, now);
    assert_eq!(core.notify.lock().cursor("deps:tool"), Some(gap.get()));
    assert!(!tick(&core));
    let next = record(&core, &proposal("tool"), Some(gap));
    for _ in 0..3 {
        core.notify.hint_proposals();
        scanner.poll(&core, &|| false, now);
    }
    assert!(tick(&core));
    assert!(tick(&core));
    assert!(!tick(&core));
    assert_eq!(f.transport.requests().len(), 2);
    assert!(
        f.transport
            .requests()
            .iter()
            .all(|r| r.event_id == format!("deps-tool-{next}"))
    );
}

#[test]
fn webhook_cursor_does_not_advance_on_outbox_failure() {
    let mut f = fixture();
    let core = f.core();
    scan(&core);
    let id = record(&core, &proposal("tool"), None);
    let file = f.path(outbox::FILE);
    let saved = f.path("saved");
    fs::rename(&file, &saved).unwrap();
    fs::create_dir(&file).unwrap();
    scan(&core);
    assert_eq!(core.notify.lock().cursor("deps:tool"), Some(0));
    assert!(core.notify.lock().pending.is_empty());
    assert_eq!(f.outcomes(), ["dropped"]);
    fs::remove_dir(&file).unwrap();
    fs::rename(saved, file).unwrap();
    scan(&core);
    assert_eq!(core.notify.lock().cursor("deps:tool"), Some(id.get()));
    assert!(tick(&core));
    assert!(tick(&core));
    assert!(!tick(&core));
}

#[test]
fn webhook_worker_scans_on_each_handler_return_well_before_fallback() {
    let mut f = fixture();
    let mut core = f.core();
    core.opts.catch_up_every = Duration::from_secs(3600);
    with_server(&core, |server| {
        let done = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let wait = |condition: &dyn Fn() -> bool| {
            while !condition() {
                assert!(Instant::now() < deadline, "notify worker did not scan");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                run(&core, &|| {
                    done.load(Ordering::SeqCst) || Instant::now() >= deadline
                })
            });
            wait(&|| core.notify.lock().cursor("deps:tool") == Some(0));
            let mut last = None;
            // The hints are unconditional, including on error returns. Seed
            // directly in the store; no real publish, fetch or install.
            for (method, params) in [
                ("publish", json!({"group":{"id":1,"batches":[]}})),
                (
                    "deps_propose",
                    json!({"session":"s-abcdefgh","repo":"tool","switch":false}),
                ),
                ("sync", json!({"fetch":false})),
            ] {
                let id = record(&core, &proposal("tool"), last);
                let line = json!({"id":1,"method":method,"params":params}).to_string();
                server.handle(crate::rpc::parse_request(line.as_bytes()).unwrap());
                wait(&|| {
                    f.transport
                        .requests()
                        .iter()
                        .filter(|r| r.event_id == format!("deps-tool-{id}"))
                        .count()
                        == 2
                });
                last = Some(id);
            }
            done.store(true, Ordering::SeqCst);
        });
    });
    scan(&core);
    assert!(!tick(&core));
    assert_eq!(f.transport.requests().len(), 6);
}

/// open_proposals includes drafts only for sessions still in the store.
fn draft(core: &Core) -> ProposalId {
    let mut new = proposal("tool");
    let at = core.notify.now();
    let set = DepsSet {
        id: new.from.clone(),
        repo: new.repo.clone(),
        inputs_hash: new.from_inputs.clone(),
        platform: "darwin-arm64".into(),
        toolchain: "test".into(),
        dirs: vec![],
    };
    core.store
        .record_deps_set(&set, DepsOrigin::Empty, None, at)
        .unwrap();
    let base = BaseGen {
        repo: new.repo.clone(),
        tree: new.tree.take().unwrap(),
        deps: set.id,
    };
    core.store
        .record_base_gen(
            &base,
            &BaseManifest {
                tree: base.tree.clone(),
                entries: Default::default(),
            },
            at,
        )
        .unwrap();
    let id = SessionId::try_from("s-abcdefgh".to_owned()).unwrap();
    let root = core.store.root().join("sessions").join(id.as_str());
    let ws = WorkspaceState {
        base,
        head: new.head.take().unwrap(),
        path: root.join("tool"),
        tracked: true,
    };
    core.store
        .create_session(
            &SessionManifest {
                id: id.clone(),
                ticket: None,
                agent: None,
                root,
                repos: [(new.repo.clone(), ws)].into(),
            },
            at,
        )
        .unwrap();
    new.origin = Some(id);
    record(core, &new, None)
}

#[test]
fn webhook_older_draft_can_become_pending_after_a_newer_id_and_restart() {
    let mut f = fixture();
    let mut core = f.core();
    scan(&core);
    let older = draft(&core);
    scan(&core);
    assert!(!tick(&core));
    let p = proposal("tool");
    let newer = record(&core, &p, None);
    scan(&core);
    assert!(tick(&core));
    assert!(tick(&core));
    f.clock.advance(TTL);
    core.notify = Notifier::open(&core.opts);
    scan(&core);
    assert!(!tick(&core));
    assert!(
        core.store
            .promote_proposal(older, &p.tree.unwrap(), &p.head.unwrap(), f.clock.now())
            .unwrap()
    );
    scan(&core);
    assert!(tick(&core));
    assert!(tick(&core));
    scan(&core);
    assert!(!tick(&core));
    let ids: Vec<_> = f
        .transport
        .requests()
        .into_iter()
        .map(|r| r.event_id)
        .collect();
    assert_eq!(
        ids,
        [newer, newer, older, older].map(|id| format!("deps-tool-{id}"))
    );
}
