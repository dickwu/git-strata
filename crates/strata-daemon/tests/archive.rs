//! Daemon integration tests for store auto-archiving, lazy ArchivePool wiring,
//! and on-demand RPC archive queries (`archive_stats`, `archive_list`,
//! `archive_show`, `archive_run`).

mod support;

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use strata_daemon::handlers::{Server, Trackers};
use strata_daemon::rpc::parse_request;
use strata_daemon::startup::{self, Core, Daemon};
use strata_store::{ArchiveConfig, DepsOrigin, Lifecycle, PublishPhase, Store};
use strata_types::{
    BaseGen, BaseManifest, Batch, Checkpoint, CheckpointId, CheckpointReason, CommitOid, DepsSetId,
    EntryKind, OverlayEntry, ReleaseGroup, RepoName, RepoPath, SessionId, SessionManifest, TreeOid,
    WorkspaceState,
};
use support::Dfx;

fn utc_days(days: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(days * 86_400)
}

fn call(server: &Server<'_, '_>, method: &str, params: Value) -> Value {
    let line = json!({ "id": 1, "method": method, "params": params }).to_string();
    let reply = server.handle(parse_request(line.as_bytes()).unwrap()).0;
    assert_eq!(reply["id"], 1);
    reply
}

fn data(reply: Value) -> Value {
    assert_eq!(reply["ok"], true, "{reply}");
    reply["data"].clone()
}

/// How many archive passes said `what` on stderr.
fn pass_lines(fx: &Dfx, what: &str) -> usize {
    let lines = fx.alerts().into_iter();
    lines
        .filter(|l| l.contains(" store archive: ") && l.contains(what))
        .count()
}

fn serve<T>(core: &Core, f: impl FnOnce(&Server<'_, '_>) -> T) -> T {
    let daemon = Daemon::start(core).unwrap();
    let trackers = Trackers::new(core);
    f(&Server::new(&daemon, &trackers))
}

fn seed_base(store: &Store, repo: &RepoName) -> BaseGen {
    let base = BaseGen {
        repo: repo.clone(),
        tree: TreeOid::try_from("1".repeat(40)).unwrap(),
        deps: DepsSetId::try_from("2".repeat(64)).unwrap(),
    };
    let set = strata_types::DepsSet {
        id: base.deps.clone(),
        repo: repo.clone(),
        inputs_hash: "0".repeat(64),
        platform: "darwin-arm64".into(),
        toolchain: "none".into(),
        dirs: vec![],
    };
    store
        .record_deps_set(&set, DepsOrigin::Empty, None, utc_days(20_000))
        .unwrap();
    let manifest = BaseManifest {
        tree: base.tree.clone(),
        entries: BTreeMap::new(),
    };
    store
        .record_base_gen(&base, &manifest, utc_days(20_000))
        .unwrap();
    base
}

fn seed_session(
    store: &Store,
    root: &std::path::Path,
    id: &str,
    ticket: &str,
    repo: &RepoName,
    base: &BaseGen,
    created: SystemTime,
) -> SessionId {
    let sid = SessionId::try_from(id.to_string()).unwrap();
    let mut repos = BTreeMap::new();
    repos.insert(
        repo.clone(),
        WorkspaceState {
            base: base.clone(),
            head: CommitOid::try_from("3".repeat(40)).unwrap(),
            path: root.join("sessions").join(id).join(repo.as_str()),
            tracked: true,
        },
    );
    let manifest = SessionManifest {
        id: sid.clone(),
        ticket: Some(ticket.to_string()),
        agent: None,
        root: root.join("sessions").join(id),
        repos,
    };
    store.create_session(&manifest, created).unwrap();
    assert!(
        store
            .set_lifecycle(&sid, Lifecycle::Creating, Lifecycle::Active, None, created)
            .unwrap()
    );
    sid
}

fn mark_removed(store: &Store, id: &SessionId, at: SystemTime) {
    assert!(
        store
            .set_lifecycle(id, Lifecycle::Active, Lifecycle::Removing, None, at)
            .unwrap()
    );
    assert!(
        store
            .set_lifecycle(id, Lifecycle::Removing, Lifecycle::Removed, None, at)
            .unwrap()
    );
}

fn seed_cp_and_publish(
    store: &Store,
    root: &std::path::Path,
    sid: &SessionId,
    repo: &RepoName,
    base: &BaseGen,
    phase: PublishPhase,
    at: SystemTime,
) {
    let tmp_file = root.join("archive-blob-seed.txt");
    std::fs::write(&tmp_file, b"archive test payload").unwrap();
    let blob = store.put_blob(&tmp_file).unwrap();
    let cp = store
        .record_checkpoint(Checkpoint {
            id: CheckpointId::from(1i64),
            session: sid.clone(),
            repo: repo.clone(),
            base: base.clone(),
            at,
            reason: CheckpointReason::Manual {
                message: "snap".into(),
            },
            entries: vec![OverlayEntry {
                path: RepoPath::try_from("a.txt".to_string()).unwrap(),
                kind: EntryKind::Added { blob },
                mode: 0o100644,
            }],
        })
        .unwrap();
    let group = ReleaseGroup {
        id: 0,
        batches: vec![Batch {
            session: sid.clone(),
            repo: repo.clone(),
            checkpoint: cp,
            paths: vec![RepoPath::try_from("a.txt".to_string()).unwrap()],
        }],
    };
    let pid = store.record_publish(&group, at).unwrap();
    match phase {
        PublishPhase::Running => {}
        PublishPhase::Done => {
            store
                .set_publish_phase(pid, PublishPhase::Running, PublishPhase::Done, None, at)
                .unwrap();
        }
        PublishPhase::Unknown => {
            store
                .set_publish_phase(pid, PublishPhase::Running, PublishPhase::Unknown, None, at)
                .unwrap();
        }
    }
}

#[test]
fn daemon_startup_opens_zero_shards_and_lazy_session_opens_only_target_shard() {
    let fx = Dfx::new();
    let repo = RepoName::try_from("tool".to_string()).unwrap();
    let root = fx.config.paths.root.clone();

    // Pre-populate two archive shards (2025-11 and 2025-12) before daemon boot.
    let (sid_nov, sid_dec) = {
        let store = Store::open(&root, &[]).unwrap();
        let base = seed_base(&store, &repo);
        let t_nov = utc_days(20_407);
        let t_dec = utc_days(20_437);
        let s1 = seed_session(&store, &root, "s-aaaaaaaa", "NOV-1", &repo, &base, t_nov);
        seed_cp_and_publish(&store, &root, &s1, &repo, &base, PublishPhase::Done, t_nov);
        mark_removed(&store, &s1, t_nov);

        let s2 = seed_session(&store, &root, "s-bbbbbbbb", "DEC-1", &repo, &base, t_dec);
        seed_cp_and_publish(&store, &root, &s2, &repo, &base, PublishPhase::Done, t_dec);
        mark_removed(&store, &s2, t_dec);

        let rep = store
            .archive_cold_sessions(
                &ArchiveConfig {
                    retention_secs: 0,
                    max_sessions_per_batch: 10,
                    compact: false,
                    ..Default::default()
                },
                utc_days(20_500),
                &|| false,
            )
            .unwrap();
        assert_eq!(rep.archived_sessions, 2);
        assert_eq!(rep.shards_touched.len(), 2);
        store.close().unwrap();
        (s1, s2)
    };

    // Boot daemon with pre-existing archive shards.
    let core = fx.prepare().unwrap();
    assert_eq!(core.store.archive_open_shard_count(), 0);
    serve(&core, |server| {
        let features = data(call(server, "daemon_status", json!({})))["features"].clone();
        assert!(
            features
                .as_array()
                .unwrap()
                .contains(&json!("store.archive")),
            "missing store.archive feature: {features}"
        );

        // The figures come from the index: no shard is opened.
        let st = data(call(server, "archive_stats", json!({})));
        assert_eq!(st["shard_count"], 2);
        assert_eq!(st["session_count"], 2);
        assert_eq!(st["open_shards"], 0);
        assert_eq!(st["shards"].as_array().unwrap().len(), 2);

        // So does the list.
        let list = data(call(
            server,
            "archive_list",
            json!({ "repo": "tool", "limit": 10 }),
        ));
        assert_eq!(list["open_shards"], 0);
        assert_eq!(list["sessions"].as_array().unwrap().len(), 2);

        // Showing a session opens its shard and no other.
        let detail = data(call(
            server,
            "archive_show",
            json!({ "session": sid_nov.as_str() }),
        ));
        assert_eq!(detail["open_shards"], 1);
        assert_eq!(detail["session"]["manifest"]["id"], sid_nov.as_str());
        assert_eq!(detail["session"]["manifest"]["ticket"], "NOV-1");
        assert_eq!(detail["session"]["lifecycle"], "removed");
        assert_eq!(detail["checkpoints"].as_array().unwrap().len(), 1);
        assert_eq!(detail["publishes"].as_array().unwrap().len(), 1);
        assert_eq!(detail["publishes"][0]["phase"], "done");

        // Second shard is still untouched until requested.
        assert_eq!(
            data(call(server, "archive_stats", json!({})))["open_shards"],
            1
        );
        let detail2 = data(call(
            server,
            "archive_show",
            json!({ "session": sid_dec.as_str() }),
        ));
        assert_eq!(detail2["open_shards"], 2);
        assert_eq!(detail2["session"]["manifest"]["ticket"], "DEC-1");

        // Missing archived session returns NoSuchSession.
        let missing = call(server, "archive_show", json!({ "session": "s-zzzzzzzz" }));
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["error"]["code"], "NoSuchSession");
    });
    core.close().unwrap();
}

#[test]
fn archive_run_archives_cold_and_skips_active_and_inflight_publishes() {
    let fx = Dfx::new();
    let repo = RepoName::try_from("tool".to_string()).unwrap();
    let root = fx.config.paths.root.clone();
    let core = fx.prepare().unwrap();
    let base = seed_base(&core.store, &repo);
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);

    let s_cold = seed_session(
        &core.store,
        &root,
        "s-cccccccc",
        "COLD-1",
        &repo,
        &base,
        old,
    );
    seed_cp_and_publish(
        &core.store,
        &root,
        &s_cold,
        &repo,
        &base,
        PublishPhase::Done,
        old,
    );
    mark_removed(&core.store, &s_cold, old);

    let s_active = seed_session(&core.store, &root, "s-dddddddd", "ACT-1", &repo, &base, old);

    let s_running = seed_session(&core.store, &root, "s-eeeeeeee", "RUN-1", &repo, &base, old);
    seed_cp_and_publish(
        &core.store,
        &root,
        &s_running,
        &repo,
        &base,
        PublishPhase::Running,
        old,
    );
    mark_removed(&core.store, &s_running, old);

    let s_unknown = seed_session(&core.store, &root, "s-ffffffff", "UNK-1", &repo, &base, old);
    seed_cp_and_publish(
        &core.store,
        &root,
        &s_unknown,
        &repo,
        &base,
        PublishPhase::Unknown,
        old,
    );
    mark_removed(&core.store, &s_unknown, old);

    serve(&core, |server| {
        let rep = data(call(
            server,
            "archive_run",
            json!({ "retention_secs": 3600, "compact": false }),
        ));
        assert_eq!(rep["archived_sessions"], 1);
        assert_eq!(rep["open_shards"], 0);
        assert_eq!(pass_lines(&fx, "archived_sessions=1"), 1);

        let list = data(call(server, "archive_list", json!({})));
        let ids: Vec<&str> = list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![s_cold.as_str()]);

        assert!(core.store.session(&s_cold).unwrap().is_none());
        assert!(core.store.session(&s_active).unwrap().is_some());
        assert!(core.store.session(&s_running).unwrap().is_some());
        assert!(core.store.session(&s_unknown).unwrap().is_some());
    });
    core.close().unwrap();
}

#[test]
fn background_auto_archiver_sweeps_after_ready_and_evicts_idle_shards() {
    let fx = Dfx::new();
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(fx.config_dir.join("config.toml"))
            .unwrap();
        writeln!(
            f,
            "\n[store.archive]\nenabled = true\nretention_secs = 0\nstartup_delay_secs = 0\ninterval_secs = 1\nshard_idle_ttl_secs = 1\n"
        )
        .unwrap();
    }
    let repo = RepoName::try_from("tool".to_string()).unwrap();
    let root = fx.config.paths.root.clone();
    let core = fx.prepare().unwrap();
    let base = seed_base(&core.store, &repo);
    let old = SystemTime::now() - Duration::from_secs(3600);
    let sid = seed_session(&core.store, &root, "s-gggggggg", "BG-1", &repo, &base, old);
    seed_cp_and_publish(
        &core.store,
        &root,
        &sid,
        &repo,
        &base,
        PublishPhase::Done,
        old,
    );
    mark_removed(&core.store, &sid, old);

    let daemon = Daemon::start(&core).unwrap();
    let listener = startup::bind(&core.opts.socket).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let sock = core.opts.socket.clone();

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    std::thread::scope(|s| {
        let h = s.spawn(|| strata_daemon::handlers::serve(&daemon, &listener, &stop_bg));
        let _stop_guard = StopOnDrop(stop.clone());

        let rpc_call = |method: &str, params: Value| -> Value {
            strata_daemon::client::call(&sock, method, params).unwrap()
        };

        // A sweep that meets a gc waits for its next round.
        fx.wait_first_gc("tool");
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let st = rpc_call("archive_stats", json!({}));
            if st["session_count"].as_u64().unwrap_or(0) >= 1 {
                assert_eq!(st["open_shards"], 0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "background archiver did not sweep: {st}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        let detail = rpc_call("archive_show", json!({ "session": sid.as_str() }));
        assert_eq!(detail["open_shards"], 1);
        assert_eq!(detail["session"]["manifest"]["ticket"], "BG-1");

        let evict_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let st = rpc_call("archive_stats", json!({}));
            if st["open_shards"].as_u64() == Some(0) {
                break;
            }
            assert!(
                Instant::now() < evict_deadline,
                "idle shard was not evicted: {st}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        // A pass that finds nothing is on record as well.
        let line_deadline = Instant::now() + Duration::from_secs(60);
        while pass_lines(&fx, "nothing to do") == 0 {
            assert!(Instant::now() < line_deadline, "{:?}", fx.alerts());
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
    });
    assert_eq!(pass_lines(&fx, "archived_sessions=1"), 1);
    core.close().unwrap();
}
