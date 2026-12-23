//! Checkpoint history by exact session id (store.md "Session history"):
//! pages and their cursors, filters, closed and archived sessions, what is
//! gone.
mod support;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime};

use strata_store::{
    ArchiveConfig, HistoryFilter, HistoryPage, HistoryState, Lifecycle, ReasonKind, Seam, Store,
};
use strata_types::{
    BaseGen, BaseManifest, Checkpoint, CheckpointReason, Code, CommitOid, EntryKind, ManifestEntry,
    OverlayEntry, RepoName, SessionId, SessionManifest, StrataError, TreeOid, WorkspaceState,
};
use support::world::*;
use support::*;

const DAY: Duration = Duration::from_secs(86_400);

fn session(env: &Env, store: &Store, id: &str) -> SessionId {
    let sid = SessionId::try_from(id.to_string()).unwrap();
    let root = env.root.join("sessions").join(id);
    let ws = WorkspaceState {
        base: gen1(),
        head: CommitOid::try_from("3".repeat(40)).unwrap(),
        path: root.join("app"),
        tracked: true,
    };
    let manifest = SessionManifest {
        id: sid.clone(),
        ticket: Some("T-9".into()),
        agent: None,
        root,
        repos: BTreeMap::from([(repo(), ws)]),
    };
    store.create_session(&manifest, t(10)).unwrap();
    assert!(
        store
            .set_lifecycle(&sid, Lifecycle::Creating, Lifecycle::Active, None, t(11))
            .unwrap()
    );
    sid
}

fn close(store: &Store, id: &SessionId, at: SystemTime) {
    for (from, to) in [
        (Lifecycle::Active, Lifecycle::Removing),
        (Lifecycle::Removing, Lifecycle::Removed),
    ] {
        assert!(store.set_lifecycle(id, from, to, None, at).unwrap());
    }
}

fn archive(store: &Store, now: SystemTime) -> u64 {
    let cfg = ArchiveConfig {
        retention_secs: 0,
        compact: false,
        ..ArchiveConfig::default()
    };
    store
        .archive_cold_sessions(&cfg, now, &|| false)
        .unwrap()
        .archived_sessions
}

fn record(
    store: &Store,
    id: &SessionId,
    reason: CheckpointReason,
    entries: Vec<OverlayEntry>,
) -> u64 {
    let cp = Checkpoint {
        session: id.clone(),
        reason,
        ..tool_cp("unused", entries)
    };
    store.record_checkpoint(cp).unwrap().get()
}

fn manual(message: &str) -> CheckpointReason {
    CheckpointReason::Manual {
        message: message.into(),
    }
}

fn ids(page: &HistoryPage) -> Vec<u64> {
    page.checkpoints.iter().map(|c| c.id.get()).collect()
}

/// Every id the listing has, page by page.
fn walk(store: &Store, id: &SessionId, filter: &HistoryFilter, limit: usize) -> Vec<u64> {
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .history_page(id, filter, cursor.as_deref(), limit)
            .unwrap();
        assert!(page.checkpoints.len() <= limit);
        out.extend(ids(&page));
        match page.next {
            Some(next) => cursor = Some(next),
            None => return out,
        }
    }
}

#[test]
fn pages_are_newest_first_and_hold_every_checkpoint_once() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    for i in 0..7 {
        record(&store, &sid(), manual(&format!("m{i}")), vec![]);
    }
    let all = HistoryFilter::default();
    for limit in [1, 2, 3, 6, 7, 8, 100] {
        assert_eq!(
            walk(&store, &sid(), &all, limit),
            [7, 6, 5, 4, 3, 2, 1],
            "limit {limit}"
        );
    }
    // A page that ends exactly at the oldest checkpoint is the last one.
    assert_eq!(
        store.history_page(&sid(), &all, None, 7).unwrap().next,
        None
    );
}

#[test]
fn a_cursor_keeps_its_place_while_the_session_grows_and_is_archived() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let s = session(&env, &store, "s-growsaaa");
    for i in 0..6 {
        record(&store, &s, manual(&format!("m{i}")), vec![]);
    }
    let all = HistoryFilter::default();
    let first = store.history_page(&s, &all, None, 2).unwrap();
    assert_eq!(ids(&first), [6, 5]);
    assert_eq!(first.session.state, HistoryState::Open);

    record(&store, &s, manual("later"), vec![]);
    let second = store
        .history_page(&s, &all, first.next.as_deref(), 2)
        .unwrap();
    assert_eq!(ids(&second), [4, 3], "a newer checkpoint shifts nothing");

    close(&store, &s, t(100));
    assert_eq!(archive(&store, t(200)), 1);
    let third = store
        .history_page(&s, &all, second.next.as_deref(), 2)
        .unwrap();
    assert_eq!(ids(&third), [2, 1], "the archive keeps ids and order");
    assert!(matches!(third.session.state, HistoryState::Archived { .. }));
    assert_eq!(third.next, None);
}

#[test]
fn a_cursor_is_refused_by_any_other_listing() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let other = session(&env, &store, "s-otheraaa");
    for s in [sid(), other.clone()] {
        for i in 0..3 {
            record(&store, &s, manual(&format!("m{i}")), vec![]);
        }
    }
    let all = HistoryFilter::default();
    let next = store
        .history_page(&sid(), &all, None, 1)
        .unwrap()
        .next
        .unwrap();
    let refused =
        |s: &SessionId, f: &HistoryFilter| store.history_page(s, f, Some(&next), 1).unwrap_err();

    assert_reason(
        &refused(&other, &all),
        Code::InvalidInput,
        "cursor_mismatch",
    );
    for f in [
        HistoryFilter {
            repo: Some(repo()),
            ..all.clone()
        },
        HistoryFilter {
            reasons: [ReasonKind::Manual].into(),
            ..all.clone()
        },
        HistoryFilter {
            path: Some(rp("a.txt")),
            ..all.clone()
        },
    ] {
        assert_reason(&refused(&sid(), &f), Code::InvalidInput, "cursor_mismatch");
    }
    // The page size is not part of the listing.
    assert_eq!(
        ids(&store.history_page(&sid(), &all, Some(&next), 5).unwrap()),
        [2, 1]
    );
    let e = store.history_page(&sid(), &all, Some("2"), 1).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "cursor_malformed");
}

#[test]
fn filters_pick_by_reason_and_by_changed_path() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"x").unwrap();
    let renamed = OverlayEntry {
        path: rp("new/name.txt"),
        kind: EntryKind::Renamed {
            from: rp("old/name.txt"),
            blob: blob.clone(),
        },
        mode: 0o100644,
    };
    let call = |id: &str| CheckpointReason::ToolCall { id: id.into() };
    record(&store, &sid(), call("1"), vec![added("dir/a.txt", &blob)]);
    record(
        &store,
        &sid(),
        manual("2"),
        vec![added("dir-b.txt", &blob), added("dir.c", &blob)],
    );
    record(
        &store,
        &sid(),
        CheckpointReason::BeforePublish,
        vec![deleted("dir")],
    );
    record(&store, &sid(), call("4"), vec![renamed]);

    let by_path = |p: &str| {
        walk(
            &store,
            &sid(),
            &HistoryFilter {
                path: Some(rp(p)),
                ..Default::default()
            },
            10,
        )
    };
    assert_eq!(
        by_path("dir"),
        [3, 1],
        "the path itself and what is under it, not its siblings"
    );
    assert_eq!(by_path("dir/a.txt"), [1]);
    assert_eq!(by_path("dir-b.txt"), [2]);
    assert_eq!(
        by_path("old"),
        [4],
        "a rename also changes the path it left"
    );
    assert_eq!(by_path("new/name.txt"), [4]);
    assert!(by_path("absent").is_empty());

    let by_reason = |r: &[ReasonKind]| {
        walk(
            &store,
            &sid(),
            &HistoryFilter {
                reasons: r.iter().copied().collect(),
                ..Default::default()
            },
            1,
        )
    };
    assert_eq!(by_reason(&[ReasonKind::ToolCall]), [4, 1]);
    assert_eq!(
        by_reason(&[ReasonKind::Manual, ReasonKind::BeforePublish]),
        [3, 2]
    );
    assert!(by_reason(&[ReasonKind::BeforeRemove]).is_empty());
    let both = HistoryFilter {
        reasons: [ReasonKind::ToolCall].into(),
        path: Some(rp("dir")),
        repo: Some(repo()),
    };
    assert_eq!(walk(&store, &sid(), &both, 10), [1]);
}

/// The checkpoints of `s` that a few paths find.
fn by_paths(store: &Store, s: &SessionId) -> [Vec<u64>; 4] {
    ["dir", "gone.txt", "other.txt", "absent"].map(|p| {
        let only = HistoryFilter {
            path: Some(rp(p)),
            ..Default::default()
        };
        walk(store, s, &only, 2)
    })
}

/// Checkpoints 1 to 3 and 5 to 6 share a list, 4 has another one.
fn shared_lists(env: &Env, store: &Store) -> (SessionId, [Vec<u64>; 4]) {
    world(env, store);
    let s = session(env, store, "s-sharedaa");
    let blob = store.put_bytes(b"x").unwrap();
    for n in 1..=6 {
        let entries = match n {
            4 => vec![added("other.txt", &blob)],
            _ => vec![added("dir/a.txt", &blob), deleted("gone.txt")],
        };
        assert_eq!(record(store, &s, manual("m"), entries), n);
    }
    let same = vec![6, 5, 3, 2, 1];
    (s, [same.clone(), same, vec![4], vec![]])
}

fn references(db: &Path) -> Value {
    val(&ro(db), "SELECT count(*) FROM checkpoint_overlay_refs")
}

#[test]
fn a_path_finds_every_checkpoint_of_a_shared_list() {
    let env = env();
    let store = env.open();
    let (s, found) = shared_lists(&env, &store);
    assert_eq!(references(&env.db()), Value::Integer(3));
    assert_eq!(by_paths(&store, &s), found, "open");
    close(&store, &s, t(100));
    assert_eq!(by_paths(&store, &s), found, "closed");
    assert_eq!(archive(&store, t(200)), 1);
    let shard = env.store_dir().join("archives/1970-01.db");
    assert_eq!(references(&shard), Value::Integer(3));
    assert_eq!(by_paths(&store, &s), found, "archived");
    // As 0.3.15 wrote it.
    store.configure_archive_pool(0, Duration::ZERO);
    bare(&shard).execute_batch(TO_V8).unwrap();
    assert_eq!(by_paths(&store, &s), found, "in a shard of v8");
}

#[test]
fn a_path_finds_the_lists_of_a_store_from_before_they_were_shared() {
    let env = env();
    let store = env.open();
    let (s, found) = shared_lists(&env, &store);
    store.close().unwrap();
    bare(&env.db()).execute_batch(&back_to(8)).unwrap();
    let old = Store::open_read_only(&env.root).unwrap();
    assert_eq!(by_paths(&old, &s), found);
}

#[test]
fn every_reason_is_filtered_by_the_name_the_store_records() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let recorded = [
        (
            ReasonKind::ToolCall,
            CheckpointReason::ToolCall { id: "c".into() },
        ),
        (ReasonKind::Manual, manual("m")),
        (ReasonKind::BeforePublish, CheckpointReason::BeforePublish),
        (ReasonKind::BeforeRestore, CheckpointReason::BeforeRestore),
        (ReasonKind::BeforeRollout, CheckpointReason::BeforeRollout),
        (ReasonKind::BeforeRemove, CheckpointReason::BeforeRemove),
    ];
    assert_eq!(recorded.len(), ReasonKind::ALL.len());
    for (kind, reason) in recorded {
        let n = record(&store, &sid(), reason, vec![]);
        let only = HistoryFilter {
            reasons: [kind].into(),
            ..Default::default()
        };
        assert_eq!(walk(&store, &sid(), &only, 10), [n], "{kind:?}");
    }
}

#[test]
fn a_repo_outside_the_session_is_an_error_not_an_empty_list() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let f = HistoryFilter {
        repo: Some(RepoName::try_from("web".to_string()).unwrap()),
        ..Default::default()
    };
    let e = store.history_page(&sid(), &f, None, 10).unwrap_err();
    assert_reason(&e, Code::NoSuchRepo, "not_in_session");
    assert!(
        !e.message.contains("git-strata add"),
        "a closed session takes no repo: {}",
        e.message
    );
}

#[test]
fn closed_and_archived_history_reads_back_unchanged() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"kept").unwrap();
    let s = session(&env, &store, "s-closedaa");
    let n = record(
        &store,
        &s,
        manual("m"),
        vec![added("a.txt", &blob), deleted("b.txt")],
    );
    let (open, before) = store.history_checkpoint(&s, cid(n)).unwrap();
    assert_eq!(open.state, HistoryState::Open);

    close(&store, &s, t(100));
    let (closed, same) = store.history_checkpoint(&s, cid(n)).unwrap();
    assert_eq!(
        (closed.state, closed.record.removed),
        (HistoryState::Closed, Some(t(100)))
    );
    assert_eq!(same, before);

    assert_eq!(archive(&store, t(200)), 1);
    let (archived, same) = store.history_checkpoint(&s, cid(n)).unwrap();
    assert!(
        matches!(archived.state, HistoryState::Archived { .. }),
        "{:?}",
        archived.state
    );
    assert_eq!(archived.record.manifest.ticket.as_deref(), Some("T-9"));
    assert_eq!(same, before);
    let e = store.history_checkpoint(&s, cid(n + 1)).unwrap_err();
    assert_code(&e, Code::NoSuchCheckpoint);

    // Reading brought nothing back.
    assert_eq!(store.session(&s).unwrap(), None);
    assert!(store.sessions().unwrap().iter().all(|r| r.manifest.id != s));
}

#[test]
fn a_session_gc_took_is_as_unknown_as_one_that_never_was() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let s = session(&env, &store, "s-reapedaa");
    record(&store, &s, manual("m"), vec![]);
    close(&store, &s, SystemTime::now() - 29 * DAY);
    store.gc(30 * DAY).unwrap();
    assert!(
        store
            .history_page(&s, &HistoryFilter::default(), None, 10)
            .is_ok(),
        "inside the window"
    );

    store.gc(28 * DAY).unwrap();
    let never = SessionId::try_from("s-neveraaa".to_string()).unwrap();
    for id in [&s, &never] {
        let e = store
            .history_page(id, &HistoryFilter::default(), None, 10)
            .unwrap_err();
        assert_reason(&e, Code::NoSuchSession, "no_history");
        assert_reason(
            &store.history_checkpoint(id, cid(1)).unwrap_err(),
            Code::NoSuchSession,
            "no_history",
        );
    }
}

/// Every way to read a session's history gives the same `reason`.
#[track_caller]
fn assert_unknown(reads: [Result<usize, StrataError>; 3], reason: &str) {
    for r in reads {
        assert_reason(&r.unwrap_err(), Code::NoSuchSession, reason);
    }
}

/// How many checkpoints a list of `s` has, and changes its second and third.
fn read_all_ways(store: &Store, s: &SessionId) -> [Result<usize, StrataError>; 3] {
    let repo_only = HistoryFilter {
        repo: Some(repo()),
        ..HistoryFilter::default()
    };
    let changes = |n| {
        store
            .history_checkpoint(s, cid(n))
            .map(|(_, cp)| cp.entries.len())
    };
    [
        store
            .history_page(s, &repo_only, None, 10)
            .map(|page| page.checkpoints.len()),
        changes(2),
        changes(3),
    ]
}

/// Checkpoints of two changes, one and none.
fn three_checkpoints(store: &Store, s: &SessionId) {
    let blob = store.put_bytes(b"x").unwrap();
    let changes = [
        vec![added("a.txt", &blob), added("b.txt", &blob)],
        vec![added("c.txt", &blob)],
        vec![],
    ];
    for entries in changes {
        record(store, s, manual("m"), entries);
    }
}

/// What `read_all_ways` finds of two closed sessions, one that gc deletes and
/// one that it keeps, once it has committed `step` deletes of one checkpoint
/// each.
fn during_gc(step: u64) -> [[Result<usize, StrataError>; 3]; 2] {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let both = ["s-oldaaaaa", "s-recentaa"].map(|id| session(&env, &store, id));
    for (s, closed) in both.iter().zip([t(100), SystemTime::now()]) {
        three_checkpoints(&store, s);
        close(&store, s, closed);
    }
    store.arm(Seam::GcBatchRows { rows: 1 });
    store.arm(Seam::GcPauseAfterBatch { n: step });
    std::thread::scope(|scope| {
        let gc = scope.spawn(|| store.gc(DAY));
        store.wait_paused();
        let seen = both.each_ref().map(|s| read_all_ways(&store, s));
        store.release();
        gc.join().unwrap().unwrap();
        seen
    })
}

/// gc deletes a session in committed steps. What is left between two of them is
/// not its history.
#[test]
fn a_session_gc_is_deleting_is_not_shown_in_part() {
    // The third checkpoint takes the rest of the session along.
    for (step, reason) in [
        (1, "history_deleted"),
        (2, "history_deleted"),
        (3, "no_history"),
    ] {
        let [deleted, kept] = during_gc(step);
        assert_eq!(kept, [Ok(3), Ok(1), Ok(0)], "step {step}");
        assert_unknown(deleted, reason);
    }
}

/// Delete rows of a closed store, which refuses that to all but a gc.
fn delete_rows(env: &Env, sql: &str) {
    bare(&env.db())
        .execute_batch(&format!(
            "UPDATE strata_gc_gate SET active = 1; {sql}; UPDATE strata_gc_gate SET active = 0;"
        ))
        .unwrap();
}

/// A store with one closed session of `three_checkpoints` that lacks what
/// `left_out` deletes.
fn partly_deleted(left_out: &str) -> (Env, Store, SessionId) {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let s = session(&env, &store, "s-partaaaa");
    three_checkpoints(&store, &s);
    close(&store, &s, t(100));
    store.close().unwrap();
    delete_rows(&env, left_out);
    let store = env.open();
    (env, store, s)
}

/// A gc that stopped part way leaves a session that the archiver takes as it
/// is, unless a checkpoint lacks some of its changes.
#[test]
fn a_partly_deleted_session_is_not_whole_again_in_an_archive() {
    let changes = "DELETE FROM overlay_entries";
    let checkpoints = "DELETE FROM checkpoints";
    for (left_out, archived) in [
        (
            format!("{changes} WHERE checkpoint = 1; {checkpoints} WHERE id = 1"),
            1,
        ),
        // What a gc up to 0.3.14 left.
        (format!("{changes} WHERE path = 'a.txt'"), 0),
        (format!("{changes}; {checkpoints} WHERE id < 3"), 1),
        (
            format!("{changes}; {checkpoints}; DELETE FROM workspaces"),
            1,
        ),
    ] {
        let (_env, store, s) = partly_deleted(&left_out);
        assert_unknown(read_all_ways(&store, &s), "history_deleted");
        assert_eq!(archive(&store, t(200)), archived, "{left_out}");
        let left = store.session(&s).unwrap().is_some();
        assert_eq!(left, archived == 0, "{left_out}");
        assert_unknown(read_all_ways(&store, &s), "history_deleted");
    }
}

/// A gc up to 0.3.14 could stop between the last checkpoint and the first
/// workspace. That is like a session that never had a checkpoint: only the
/// caller knows how long one is kept.
#[test]
fn a_session_without_its_checkpoints_is_left_to_the_caller() {
    let (_env, store, s) = partly_deleted("DELETE FROM overlay_entries; DELETE FROM checkpoints");
    let [page, second, third] = read_all_ways(&store, &s);
    assert_eq!(page, Ok(0));
    for r in [second, third] {
        assert_code(&r.unwrap_err(), Code::NoSuchCheckpoint);
    }
}

/// The index names a session once its shard has all of it. What the store still
/// has of a removed one is the rest of a move, not its history.
#[test]
fn a_removed_session_in_the_archive_index_is_read_from_its_shard() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let read = |s: &SessionId| {
        let page = store.history_page(s, &HistoryFilter::default(), None, 10);
        let page = page.unwrap();
        let (session, _) = store.history_checkpoint(s, cid(1)).unwrap();
        assert_eq!(session, page.session);
        (session.state, ids(&page))
    };
    let s = session(&env, &store, "s-movedaaa");
    three_checkpoints(&store, &s);
    close(&store, &s, t(100));
    assert_eq!(archive(&store, t(200)), 1);

    // The rest is made as a session of the same id.
    assert_eq!(session(&env, &store, "s-movedaaa"), s);
    record(&store, &s, manual("m"), vec![]);
    assert_eq!(read(&s), (HistoryState::Open, vec![1]), "not removed");
    close(&store, &s, t(100));
    assert_eq!(
        read(&s),
        (HistoryState::Archived { at: t(200) }, vec![3, 2, 1])
    );
}

/// A base of three files besides the one of `world`.
fn other_base(store: &Store) -> (BaseGen, BaseManifest) {
    let base = BaseGen {
        tree: TreeOid::try_from("5".repeat(40)).unwrap(),
        ..gen1()
    };
    let entry = |text: &str| ManifestEntry {
        blob: store.put_bytes(text.as_bytes()).unwrap(),
        mode: 0o100644,
        size: text.len() as u64,
    };
    let manifest = BaseManifest {
        tree: base.tree.clone(),
        entries: ["a", "b", "c"].map(|p| (rp(p), entry(p))).into(),
    };
    store.record_base_gen(&base, &manifest, t(0)).unwrap();
    (base, manifest)
}

/// gc drops a base's last generation, then its manifest in steps. The manifest
/// is gone from the first of them, not damaged.
#[test]
fn a_manifest_gc_is_deleting_reads_as_gone() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let (base, manifest) = other_base(&store);
    let read = || store.manifest(&repo(), &base.tree).unwrap();
    assert_eq!(read(), Some(manifest));

    store.arm(Seam::GcBatchRows { rows: 1 });
    // The generation, then the first of three files.
    store.arm(Seam::GcPauseAfterBatch { n: 2 });
    let (partial, report) = std::thread::scope(|scope| {
        let gc = scope.spawn(|| store.gc_repo(&repo(), Duration::ZERO));
        store.wait_paused();
        let partial = store.manifest(&repo(), &base.tree);
        store.release();
        (partial, gc.join().unwrap().unwrap())
    });
    assert_eq!(partial, Ok(None));
    assert_eq!((report.base_gens, report.base_trees), (1, 1), "{report:?}");
    assert_eq!(read(), None);
}

/// A file missing from the manifest of a base that is still there is damage.
#[test]
fn a_short_manifest_of_a_kept_base_is_corrupt() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let (base, _) = other_base(&store);
    store.close().unwrap();
    delete_rows(&env, "DELETE FROM manifest_entries WHERE path = 'b'");
    let e = env.open().manifest(&repo(), &base.tree).unwrap_err();
    assert_reason(&e, Code::Corrupt, "bad_row");
}

/// Damage the engine reports is no gc at work, even without a generation.
#[test]
fn a_manifest_the_engine_cannot_read_is_corrupt() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let (base, manifest) = other_base(&store);
    store.close().unwrap();
    delete_rows(
        &env,
        &format!("DELETE FROM base_gens WHERE tree = '{}'", base.tree),
    );
    // The store's own close moves everything from the WAL into the file.
    env.open().close().unwrap();
    let blob = manifest.entries[&rp("b")].blob.as_str().as_bytes();
    let mut db = std::fs::read(env.db()).unwrap();
    let at: Vec<usize> = (0..db.len())
        .filter(|&i| db[i..].starts_with(blob))
        .collect();
    assert!(!at.is_empty());
    for i in at {
        db[i] = 0xff; // in no UTF-8 text
    }
    std::fs::write(env.db(), db).unwrap();

    let e = env.open().manifest(&repo(), &base.tree).unwrap_err();
    assert_reason(&e, Code::Corrupt, "sqlite");
}

#[test]
fn a_store_from_before_archives_reads_without_its_index() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    record(&store, &sid(), manual("m"), vec![]);
    store.close().unwrap();
    bare(&env.db())
        .execute_batch(&format!("PRAGMA foreign_keys = 1; {}", back_to(7)))
        .unwrap();

    let ro = Store::open_read_only(&env.root).unwrap();
    assert_eq!(
        ids(&ro
            .history_page(&sid(), &HistoryFilter::default(), None, 10)
            .unwrap()),
        [1]
    );
    let never = SessionId::try_from("s-neveraaa".to_string()).unwrap();
    assert_reason(
        &ro.history_checkpoint(&never, cid(1)).unwrap_err(),
        Code::NoSuchSession,
        "no_history",
    );
}

#[test]
fn an_open_blob_outlives_its_file() {
    let env = env();
    let store = env.open();
    let id = store.put_bytes(b"still here").unwrap();
    assert_eq!(store.blob_size(&id).unwrap(), Some(10));
    let mut f = store.open_blob(&id).unwrap().expect("stored");

    std::fs::remove_file(
        env.store_dir()
            .join("blobs")
            .join(&id.as_str()[..2])
            .join(id.as_str()),
    )
    .unwrap();
    let mut text = String::new();
    f.read_to_string(&mut text).unwrap();
    assert_eq!(text, "still here");
    assert_eq!(store.blob_size(&id).unwrap(), None);
    assert!(store.open_blob(&id).unwrap().is_none());
}
