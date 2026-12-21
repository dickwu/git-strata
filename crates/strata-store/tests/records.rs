//! store.md §7, Task 7: publish records and ref audit.

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use strata_store::*;
use strata_types::{
    Action, BaseGen, BaseManifest, Batch, BlobId, Checkpoint, CheckpointId, CheckpointReason, Code,
    CommitOid, DepsSet, DepsSetId, EntryKind, OverlayEntry, ReleaseGroup, RepoName, RepoPath,
    SessionId, SessionManifest, TreeOid, WorkspaceState,
};
use support::*;

fn repo(s: &str) -> RepoName {
    RepoName::try_from(s.to_string()).unwrap()
}
fn set_id(c: char) -> DepsSetId {
    DepsSetId::try_from(c.to_string().repeat(64)).unwrap()
}
fn tree(c: char) -> TreeOid {
    TreeOid::try_from(c.to_string().repeat(40)).unwrap()
}
fn head(c: char) -> CommitOid {
    CommitOid::try_from(c.to_string().repeat(40)).unwrap()
}
fn sess(s: &str) -> SessionId {
    SessionId::try_from(format!("s-{s}")).unwrap()
}
fn rp(s: &str) -> RepoPath {
    RepoPath::try_from(s.to_string()).unwrap()
}
fn t(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(secs * 1_000_000_000 + 7)
}
fn g(r: &str, tr: char) -> BaseGen {
    BaseGen {
        repo: repo(r),
        tree: tree(tr),
        deps: set_id('a'),
    }
}
fn cid(n: u64) -> CheckpointId {
    CheckpointId::try_from(n).unwrap()
}

const REPOS: [&str; 3] = ["app", "lib", "web"];

/// Store with deps 'a' and generations <repo>/1/a and app/2/a.
fn setup() -> (Env, Store) {
    let env = env();
    let s = env.open();
    for r in REPOS {
        let set = DepsSet {
            id: set_id('a'),
            repo: repo(r),
            inputs_hash: "0".repeat(64),
            platform: "darwin-arm64".into(),
            toolchain: "none".into(),
            dirs: vec![],
        };
        s.record_deps_set(&set, DepsOrigin::Empty, None, t(1))
            .unwrap();
    }
    for b in [g("app", '1'), g("app", '2'), g("lib", '1'), g("web", '1')] {
        let m = BaseManifest {
            tree: b.tree.clone(),
            entries: BTreeMap::new(),
        };
        s.record_base_gen(&b, &m, t(1)).unwrap();
    }
    (env, s)
}

/// An active session: app and lib tracked, web untracked.
fn active(env: &Env, s: &Store, id: &SessionId) {
    let root = env.root.join("sessions").join(id.as_str());
    let mut repos = BTreeMap::new();
    for (r, tracked) in [("app", true), ("lib", true), ("web", false)] {
        repos.insert(
            repo(r),
            WorkspaceState {
                base: g(r, '1'),
                head: head('1'),
                path: root.join(r),
                tracked,
            },
        );
    }
    s.create_session(
        &SessionManifest {
            id: id.clone(),
            ticket: None,
            agent: None,
            root,
            repos,
        },
        t(10),
    )
    .unwrap();
    assert!(
        s.set_lifecycle(id, Lifecycle::Creating, Lifecycle::Active, None, t(11))
            .unwrap()
    );
}

fn cp(id: &SessionId, r: &str, reason: CheckpointReason, entries: Vec<OverlayEntry>) -> Checkpoint {
    Checkpoint {
        id: cid(999),
        session: id.clone(),
        repo: repo(r),
        base: g(r, '1'),
        at: t(50),
        reason,
        entries,
    }
}
fn manual() -> CheckpointReason {
    CheckpointReason::Manual {
        message: "m".into(),
    }
}
fn added(p: &str, b: &BlobId) -> OverlayEntry {
    OverlayEntry {
        path: rp(p),
        kind: EntryKind::Added { blob: b.clone() },
        mode: 0o100644,
    }
}
#[allow(dead_code)]
fn deleted(p: &str) -> OverlayEntry {
    OverlayEntry {
        path: rp(p),
        kind: EntryKind::Deleted,
        mode: 0,
    }
}

fn counts(env: &Env) -> (i64, i64, i64) {
    let (c, _) = raw(&env.db(), false);
    let n = |t: &str| {
        c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    (n("publishes"), n("publish_items"), n("refs_audit"))
}

/// Session a with checkpoints 1 (app) and 2 (lib); session r removed with checkpoint 1.
fn world() -> (Env, Store, SessionId, SessionId) {
    let (env, s) = setup();
    let (a, r) = (sess("aaaaaaaa"), sess("rrrrrrrr"));
    active(&env, &s, &a);
    active(&env, &s, &r);
    let x = s.put_bytes(b"x").unwrap();
    s.record_checkpoint(cp(&a, "app", manual(), vec![added("f", &x)]))
        .unwrap();
    s.record_checkpoint(cp(&a, "lib", manual(), vec![added("f", &x)]))
        .unwrap();
    s.record_checkpoint(cp(&r, "app", manual(), vec![added("f", &x)]))
        .unwrap();
    assert!(
        s.set_lifecycle(&r, Lifecycle::Active, Lifecycle::Removing, None, t(12))
            .unwrap()
    );
    assert!(
        s.set_lifecycle(&r, Lifecycle::Removing, Lifecycle::Removed, None, t(13))
            .unwrap()
    );
    (env, s, a, r)
}
fn batch(id: &SessionId, r: &str, c: u64, paths: &[&str]) -> Batch {
    Batch {
        session: id.clone(),
        repo: repo(r),
        checkpoint: cid(c),
        paths: paths.iter().map(|p| rp(p)).collect(),
    }
}
fn group(batches: Vec<Batch>) -> ReleaseGroup {
    ReleaseGroup { id: 77, batches }
}
fn change(op: RefOp, name: &str, outcome: RefOutcome, publish: Option<u64>) -> RefChange {
    RefChange {
        at: t(60),
        repo: repo("app"),
        op,
        ref_name: name.into(),
        old: Some(head('1')),
        new: head('2'),
        outcome,
        publish,
        confirmed: None,
        detail: None,
    }
}

// ------------------------------------------------------------------ tests

#[test]
fn publish_record_roundtrip_and_phase_machine() {
    let (env, s, a, r) = world();
    let gr = group(vec![
        batch(&a, "app", 1, &["z/last", "a/first", "old/renamed"]),
        batch(&a, "lib", 2, &["f"]),
    ]);
    let id = s.record_publish(&gr, t(70)).unwrap();
    assert_eq!(id, 1, "input id is ignored");
    let want = PublishRecord {
        message: None,
        group: ReleaseGroup {
            id: 1,
            batches: gr.batches.clone(),
        },
        phase: PublishPhase::Running,
        started: t(70),
        ended: None,
        outcome: None,
    };
    assert_eq!(s.publish_record(1).unwrap(), Some(want.clone()));
    assert_eq!(s.publish_record(2).unwrap(), None);
    assert_eq!(
        s.record_publish(&group(vec![batch(&a, "app", 1, &["f"])]), t(71))
            .unwrap(),
        2
    );

    // phase machine
    let out = json!({ "app": "pushed" });
    assert!(
        s.set_publish_phase(
            1,
            PublishPhase::Running,
            PublishPhase::Unknown,
            Some(&out),
            t(80)
        )
        .unwrap()
    );
    let got = s.publish_record(1).unwrap().unwrap();
    assert_eq!(
        (got.phase, got.ended, got.outcome.clone()),
        (PublishPhase::Unknown, Some(t(80)), Some(out.clone()))
    );
    assert!(
        !s.set_publish_phase(1, PublishPhase::Running, PublishPhase::Done, None, t(81))
            .unwrap(),
        "CAS on a stale phase"
    );
    assert!(
        s.set_publish_phase(1, PublishPhase::Unknown, PublishPhase::Done, None, t(82))
            .unwrap()
    );
    let got = s.publish_record(1).unwrap().unwrap();
    assert_eq!(
        (got.phase, got.ended, got.outcome, got.group),
        (PublishPhase::Done, Some(t(82)), Some(out), want.group)
    );
    for (from, to) in [
        (PublishPhase::Done, PublishPhase::Running),
        (PublishPhase::Done, PublishPhase::Unknown),
        (PublishPhase::Unknown, PublishPhase::Running),
        (PublishPhase::Running, PublishPhase::Running),
        (PublishPhase::Done, PublishPhase::Done),
    ] {
        assert_code(
            &s.set_publish_phase(1, from, to, None, t(83)).unwrap_err(),
            Code::InvalidInput,
        );
    }
    assert!(
        s.set_publish_phase(2, PublishPhase::Running, PublishPhase::Done, None, t(84))
            .unwrap()
    );
    // the outcome of a closed row can be rewritten in place (publish.md §5.7 `assign`)
    let assigned = json!({ "app": "pushed", "assigned": [] });
    assert!(
        s.set_publish_outcome(1, PublishPhase::Done, &assigned)
            .unwrap()
    );
    let got = s.publish_record(1).unwrap().unwrap();
    assert_eq!(
        (got.phase, got.ended, got.outcome),
        (PublishPhase::Done, Some(t(82)), Some(assigned))
    );
    assert!(
        !s.set_publish_outcome(1, PublishPhase::Unknown, &json!({}))
            .unwrap(),
        "CAS on a stale phase"
    );
    assert_reason(
        &s.set_publish_outcome(99, PublishPhase::Done, &json!({}))
            .unwrap_err(),
        Code::InvalidInput,
        "no_such_publish",
    );
    // an unknown publish id is a caller bug, not a lost CAS
    assert_reason(
        &s.set_publish_phase(99, PublishPhase::Running, PublishPhase::Done, None, t(85))
            .unwrap_err(),
        Code::InvalidInput,
        "no_such_publish",
    );

    // refusals write nothing
    let before = counts(&env);
    assert_code(
        &s.record_publish(&group(vec![batch(&a, "app", 9, &["f"])]), t(90))
            .unwrap_err(),
        Code::NoSuchCheckpoint,
    );
    assert_code(
        &s.record_publish(
            &group(vec![
                batch(&a, "app", 1, &["f"]),
                batch(&a, "lib", 7, &["f"]),
            ]),
            t(90),
        )
        .unwrap_err(),
        Code::NoSuchCheckpoint,
    );
    assert_code(
        &s.record_publish(&group(vec![batch(&r, "app", 1, &["f"])]), t(90))
            .unwrap_err(),
        Code::NoSuchSession,
    );
    assert_code(
        &s.record_publish(
            &group(vec![batch(&sess("nnnnnnnn"), "app", 1, &["f"])]),
            t(90),
        )
        .unwrap_err(),
        Code::NoSuchSession,
    );
    assert_code(
        &s.record_publish(&group(vec![]), t(90)).unwrap_err(),
        Code::InvalidInput,
    );
    assert_code(
        &s.record_publish(
            &group(vec![batch(&a, "app", 1, &["f"]), batch(&a, "lib", 2, &[])]),
            t(90),
        )
        .unwrap_err(),
        Code::InvalidInput,
    );
    assert_code(
        &s.record_publish(&group(vec![batch(&a, "lib", 1, &["f"])]), t(90))
            .unwrap_err(),
        Code::InvalidInput,
    );
    assert_eq!(counts(&env), before);
}

#[test]
fn open_publishes_listed_for_restart() {
    let (env, s, a, _) = world();
    for i in 0..4 {
        assert_eq!(
            s.record_publish(&group(vec![batch(&a, "app", 1, &["f"])]), t(70 + i))
                .unwrap(),
            i + 1
        );
    }
    // 1 Running, 2 Unknown, 3 Done, 4 Unknown→Done
    assert!(
        s.set_publish_phase(2, PublishPhase::Running, PublishPhase::Unknown, None, t(80))
            .unwrap()
    );
    assert!(
        s.set_publish_phase(3, PublishPhase::Running, PublishPhase::Done, None, t(80))
            .unwrap()
    );
    assert!(
        s.set_publish_phase(4, PublishPhase::Running, PublishPhase::Unknown, None, t(80))
            .unwrap()
    );
    assert!(
        s.set_publish_phase(4, PublishPhase::Unknown, PublishPhase::Done, None, t(81))
            .unwrap()
    );
    let open = |s: &Store| {
        s.open_publishes()
            .unwrap()
            .into_iter()
            .map(|p| (p.group.id, p.phase))
            .collect::<Vec<_>>()
    };
    let want = vec![(1, PublishPhase::Running), (2, PublishPhase::Unknown)];
    assert_eq!(open(&s), want);
    let full = s.open_publishes().unwrap();
    assert_eq!(full[0], s.publish_record(1).unwrap().unwrap());
    drop(s);
    let s = env.open();
    assert_eq!(open(&s), want);
    assert_eq!(s.open_publishes().unwrap(), full);
}

#[test]
fn ref_audit_only_strata_refs_for_update_ref() {
    let (env, s, a, _) = world();
    let p = s
        .record_publish(&group(vec![batch(&a, "app", 1, &["f"])]), t(70))
        .unwrap();
    let before = counts(&env);
    for c in [
        change(
            RefOp::UpdateRef,
            "refs/heads/main",
            RefOutcome::Applied,
            Some(p),
        ),
        change(
            RefOp::UpdateRef,
            "refs/strataX/main",
            RefOutcome::Applied,
            Some(p),
        ),
        change(
            RefOp::UpdateRef,
            "refs/strata/publish/main",
            RefOutcome::Pushed,
            Some(p),
        ),
        change(
            RefOp::UpdateRef,
            "refs/strata/publish/main",
            RefOutcome::Unknown,
            Some(p),
        ),
        change(
            RefOp::Push,
            "refs/heads/main",
            RefOutcome::HeadMoved,
            Some(p),
        ),
        change(RefOp::Push, "refs/heads/main", RefOutcome::Applied, Some(p)),
        change(
            RefOp::UpdateRef,
            "refs/strata/publish/main",
            RefOutcome::Applied,
            Some(99),
        ),
    ] {
        assert_code(&s.record_ref_change(&c).unwrap_err(), Code::InvalidInput);
    }
    assert_eq!(counts(&env), before);

    let c1 = change(
        RefOp::UpdateRef,
        "refs/strata/publish/main",
        RefOutcome::Applied,
        Some(p),
    );
    let mut c2 = change(
        RefOp::UpdateRef,
        "refs/strata/publish/dev",
        RefOutcome::HeadMoved,
        Some(p),
    );
    c2.old = None;
    let mut c3 = change(RefOp::Push, "refs/heads/main", RefOutcome::Pushed, Some(p));
    c3.at = t(61);
    c3.confirmed = Some(Action::PushDeploy {
        repo: repo("app"),
        branch: "main".into(),
        url: String::new(),
    });
    c3.detail = Some("remote: ok".into());
    let mut c4 = change(RefOp::Push, "refs/heads/main", RefOutcome::Refused, None);
    c4.at = t(62);
    for c in [&c1, &c2, &c3, &c4] {
        s.record_ref_change(c).unwrap();
    }
    assert_eq!(s.ref_changes(p).unwrap(), vec![c1, c2, c3.clone()]);
    assert_eq!(s.ref_changes(99).unwrap(), vec![]);
    // confirmed is stored as the Action's JSON, nothing else
    let (c, _) = raw(&env.db(), false);
    let stored: String = c
        .query_row(
            "SELECT confirmed FROM refs_audit WHERE outcome = 'pushed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stored).unwrap(),
        serde_json::to_value(c3.confirmed.unwrap()).unwrap()
    );
}

#[test]
fn publish_message_is_recorded_once_and_validated_before_insert() {
    let (env, s, a, _) = world();
    let g = group(vec![batch(&a, "app", 1, &["f"])]);
    for bad in [String::new(), "a\0b".into(), "é".repeat(32769)] {
        assert_eq!(
            s.record_publish_with_message(&g, Some(&bad), t(70))
                .unwrap_err()
                .code,
            Code::InvalidInput
        );
    }
    assert!(s.publishes().unwrap().is_empty());
    let id = s
        .record_publish_with_message(&g, Some("subject\n\nbody"), t(70))
        .unwrap();
    assert_eq!(
        s.publish_record(id).unwrap().unwrap().message.as_deref(),
        Some("subject\n\nbody")
    );
    let c = connect(&env.db());
    let e = c
        .execute(
            "UPDATE publishes SET message = 'other' WHERE id = ?1",
            [id as i64],
        )
        .unwrap_err();
    assert!(e.to_string().contains("immutable"));
    s.set_publish_phase(
        id,
        PublishPhase::Running,
        PublishPhase::Done,
        Some(&json!({"commit":"a"})),
        t(71),
    )
    .unwrap();
    assert_eq!(
        s.publish_record(id).unwrap().unwrap().message.as_deref(),
        Some("subject\n\nbody")
    );
}

#[test]
fn publishes_for_sources_matches_full_scan_and_preserves_all_items() {
    let (env, s, a, _) = world();
    let b = sess("bbbbbbbb");
    active(&env, &s, &b);
    let b_cp = s
        .record_checkpoint(Checkpoint {
            id: cid(1),
            session: b.clone(),
            repo: repo("lib"),
            base: g("lib", '1'),
            at: t(50),
            reason: CheckpointReason::Manual {
                message: "b".into(),
            },
            entries: vec![],
        })
        .unwrap();
    let b_cp = u64::from(b_cp);
    // Empty sources -> empty result, 0 queries.
    strata_store::sql::reset_query_stats();
    assert!(s.publishes_for_sources(&[]).unwrap().is_empty());
    assert_eq!(
        strata_store::sql::query_stats(),
        strata_store::sql::QueryStats {
            queries: 0,
            rows: 0
        }
    );

    // 1. Mixed-session batch: (a, app) + (b, lib) in one publish, Done.
    let p1 = s
        .record_publish(
            &group(vec![
                batch(&a, "app", 1, &["src/a.rs", "src"]),
                batch(&b, "lib", b_cp, &["lib.rs"]),
            ]),
            t(80),
        )
        .unwrap();
    s.set_publish_phase(
        p1,
        PublishPhase::Running,
        PublishPhase::Done,
        Some(&json!({"commit": "c1", "paths": ["src/a.rs"]})),
        t(81),
    )
    .unwrap();

    // 2. Unrelated publish: only (b, lib), Done.
    let p2 = s
        .record_publish(&group(vec![batch(&b, "lib", b_cp, &["other.rs"])]), t(82))
        .unwrap();
    s.set_publish_phase(
        p2,
        PublishPhase::Running,
        PublishPhase::Done,
        Some(&json!({"commit": "c2"})),
        t(83),
    )
    .unwrap();

    // 3. Repeat publish on (a, app) with Unknown phase.
    let p3 = s
        .record_publish(&group(vec![batch(&a, "app", 1, &["src/a.rs"])]), t(84))
        .unwrap();
    s.set_publish_phase(
        p3,
        PublishPhase::Running,
        PublishPhase::Unknown,
        None,
        t(85),
    )
    .unwrap();

    // 4. Running publish on (a, app) + (b, lib).
    let _p4 = s
        .record_publish(
            &group(vec![
                batch(&b, "lib", b_cp, &["x.rs"]),
                batch(&a, "app", 1, &["y.rs"]),
            ]),
            t(86),
        )
        .unwrap();

    let all = s.publishes().unwrap();
    let expected_a_app: Vec<_> = all
        .iter()
        .filter(|r| {
            r.group
                .batches
                .iter()
                .any(|bt| bt.session == a && bt.repo == repo("app"))
        })
        .cloned()
        .collect();
    let got_a_app = s
        .publishes_for_sources(&[(a.clone(), repo("app")), (a.clone(), repo("app"))])
        .unwrap();
    assert_eq!(got_a_app, expected_a_app);
    // Mixed-session batch must retain b's non-matching batch and items intact.
    assert_eq!(got_a_app[0].group.batches.len(), 2);
    assert_eq!(got_a_app[0].group.batches[1].session, b);
    assert_eq!(got_a_app[0].group.batches[1].repo, repo("lib"));
    assert_eq!(got_a_app[0].group.batches[1].paths, vec![rp("lib.rs")]);

    // Non-matching source returns empty.
    assert!(
        s.publishes_for_sources(&[(a.clone(), repo("lib"))])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn publishes_for_sources_query_and_row_count_constant_with_unrelated_history() {
    let (env, s, a, _) = world();
    let b = sess("bbbbbbbb");
    active(&env, &s, &b);
    let b_cp = s
        .record_checkpoint(Checkpoint {
            id: cid(1),
            session: b.clone(),
            repo: repo("lib"),
            base: g("lib", '1'),
            at: t(50),
            reason: CheckpointReason::Manual {
                message: "b".into(),
            },
            entries: vec![],
        })
        .unwrap();
    let b_cp = u64::from(b_cp);
    // Two relevant publishes for (a, app).
    let p1 = s
        .record_publish(&group(vec![batch(&a, "app", 1, &["f1", "f2"])]), t(100))
        .unwrap();
    s.set_publish_phase(
        p1,
        PublishPhase::Running,
        PublishPhase::Done,
        Some(&json!({"commit": "c1", "paths": ["f1", "f2"]})),
        t(101),
    )
    .unwrap();
    let p2 = s
        .record_publish(&group(vec![batch(&a, "app", 1, &["dir"])]), t(102))
        .unwrap();
    s.set_publish_phase(
        p2,
        PublishPhase::Running,
        PublishPhase::Unknown,
        None,
        t(103),
    )
    .unwrap();

    let sources = vec![(a.clone(), repo("app"))];
    // Warm the lazy reader connection pool before measuring query stats.
    let _ = s.publishes_for_sources(&sources).unwrap();
    strata_store::sql::reset_query_stats();
    let before = s.publishes_for_sources(&sources).unwrap();
    let stats_0 = strata_store::sql::query_stats();
    assert_eq!(before.len(), 2);

    // Insert 1,000 unrelated publishes in session b.
    for i in 0..1000_u64 {
        let pid = s
            .record_publish(
                &group(vec![batch(&b, "lib", b_cp, &["u1", "u2"])]),
                t(200 + i),
            )
            .unwrap();
        s.set_publish_phase(
            pid,
            PublishPhase::Running,
            PublishPhase::Done,
            Some(&json!({"commit": "cx"})),
            t(200 + i),
        )
        .unwrap();
    }

    strata_store::sql::reset_query_stats();
    let after = s.publishes_for_sources(&sources).unwrap();
    let stats_1000 = strata_store::sql::query_stats();
    assert_eq!(after, before);
    assert_eq!(
        stats_0, stats_1000,
        "query/row count must stay constant as unrelated publishes grow: 0={stats_0:?}, 1000={stats_1000:?}"
    );
    // Exact breakdown: 1 candidate-id query (2 rows) + 1 PRAGMA user_version (1 row) + 1 headers query (2 rows) + 1 items query (3 rows) = 4 queries, 8 rows.
    assert_eq!(
        stats_1000,
        strata_store::sql::QueryStats {
            queries: 4,
            rows: 8
        }
    );
}
