//! Tests for v7->v8 archive schema, cold-session shard archiver, compaction,
//! and on-demand LRU lazy read-only ArchivePool.
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use strata_store::{ArchiveConfig, Lifecycle, PublishPhase, Store};
use strata_types::{
    Batch, CheckpointReason, Code, CommitOid, ReleaseGroup, RepoPath, SessionId, SessionManifest,
    WorkspaceState,
};
use support::world::*;
use support::*;

fn utc_time(days_since_epoch: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(days_since_epoch * 86_400)
}

fn make_session(
    env: &Env,
    store: &Store,
    id: &str,
    ticket: Option<&str>,
    created: SystemTime,
) -> SessionId {
    let sid = SessionId::try_from(id.to_string()).unwrap();
    let base = gen1();
    let mut repos = BTreeMap::new();
    repos.insert(
        repo(),
        WorkspaceState {
            base,
            head: CommitOid::try_from("3".repeat(40)).unwrap(),
            path: env.root.join("sessions").join(id).join("app"),
            tracked: true,
        },
    );
    let manifest = SessionManifest {
        id: sid.clone(),
        ticket: ticket.map(String::from),
        agent: None,
        root: env.root.join("sessions").join(id),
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

fn remove_session(store: &Store, id: &SessionId, removed_at: SystemTime) {
    assert!(
        store
            .set_lifecycle(id, Lifecycle::Active, Lifecycle::Removing, None, removed_at)
            .unwrap()
    );
    assert!(
        store
            .set_lifecycle(
                id,
                Lifecycle::Removing,
                Lifecycle::Removed,
                None,
                removed_at
            )
            .unwrap()
    );
}

fn record_cp(
    store: &Store,
    id: &SessionId,
    call: &str,
    blob: &strata_types::BlobId,
    at: SystemTime,
) -> strata_types::CheckpointId {
    let base = gen1();
    store
        .record_checkpoint(strata_types::Checkpoint {
            id: cid(1),
            session: id.clone(),
            repo: repo(),
            base,
            at,
            reason: CheckpointReason::ToolCall { id: call.into() },
            entries: vec![added("a.txt", blob)],
        })
        .unwrap()
}

fn record_pub(
    store: &Store,
    id: &SessionId,
    cp: strata_types::CheckpointId,
    phase: PublishPhase,
    at: SystemTime,
) -> u64 {
    let group = ReleaseGroup {
        id: 0,
        batches: vec![Batch {
            session: id.clone(),
            repo: repo(),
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
    pid
}

#[test]
fn v7_to_v8_migration_adds_archive_index_tables() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    store.close().unwrap();

    // Strip the v8 and v9 tables to simulate a v7 store.
    {
        let c = bare(&env.db());
        c.execute_batch(
            "PRAGMA foreign_keys = 1; \
             DROP TRIGGER overlay_entries_shared_no_delete; \
             DROP TABLE checkpoint_overlay_refs; \
             DROP TABLE archived_sessions; \
             DROP TABLE archive_shards; \
             PRAGMA user_version = 7;",
        )
        .unwrap();
    }

    // Read-only open works on v7 before migration.
    let ro = Store::open_read_only(&env.root).unwrap();
    assert_eq!(ro.archive_open_shard_count(), 0);
    drop(ro);

    // Writer open migrates it cleanly.
    let store = env.open();
    assert_eq!(store.archive_open_shard_count(), 0);
    assert!(store.list_archived_sessions(None, 0).unwrap().is_empty());
    let stats = store.archive_stats().unwrap();
    assert_eq!(stats.shard_count, 0);
    assert_eq!(stats.session_count, 0);
    store.close().unwrap();

    let c = bare(&env.db());
    assert_eq!(
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        9
    );
    assert!(
        c.query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
            .optional()
            .unwrap()
            .is_none()
    );
}

#[test]
fn archive_respects_eligibility_and_skips_active_young_and_open_publishes() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"hello archive").unwrap();

    // 2025-01-15 = day 20103; now = 2025-03-15 = day 20162 (59 days later)
    let jan = utc_time(20_103);
    let mar_recent = utc_time(20_160); // 2 days before now
    let now = utc_time(20_162);

    // 1. Active session (never removed) -> MUST NOT archive
    let s_active = make_session(&env, &store, "s-activeaa", Some("ACTIVE"), jan);
    // 2. Recently removed session (2 days old < 30 days) -> MUST NOT archive
    let s_young = make_session(&env, &store, "s-youngaaa", Some("YOUNG"), jan);
    remove_session(&store, &s_young, mar_recent);
    // 3. Old removed session with RUNNING publish -> MUST NOT archive
    let s_running = make_session(&env, &store, "s-runpubaa", Some("RUN"), jan);
    let cp_run = record_cp(&store, &s_running, "c-run", &blob, jan);
    record_pub(&store, &s_running, cp_run, PublishPhase::Running, jan);
    remove_session(&store, &s_running, jan);
    // 4. Old removed session with UNKNOWN publish -> MUST NOT archive
    let s_unknown = make_session(&env, &store, "s-unkpubaa", Some("UNK"), jan);
    let cp_unk = record_cp(&store, &s_unknown, "c-unk", &blob, jan);
    record_pub(&store, &s_unknown, cp_unk, PublishPhase::Unknown, jan);
    remove_session(&store, &s_unknown, jan);
    // 5. Old removed session with DONE publish + checkpoints -> ELIGIBLE!
    let s_cold = make_session(&env, &store, "s-coldaaaa", Some("COLD-1"), jan);
    let cp_cold1 = record_cp(&store, &s_cold, "c-cold-1", &blob, jan);
    let _cp_cold2 = record_cp(&store, &s_cold, "c-cold-2", &blob, jan);
    let _pub_id = record_pub(&store, &s_cold, cp_cold1, PublishPhase::Done, jan);
    remove_session(&store, &s_cold, jan);

    let cfg = ArchiveConfig {
        retention_secs: 30 * 86_400,
        max_sessions_per_batch: 10,
        compact: false,
        ..ArchiveConfig::default()
    };
    let report = store.archive_cold_sessions(&cfg, now).unwrap();
    assert_eq!(report.reclaimed_candidates, 1);
    assert_eq!(report.archived_sessions, 1);
    assert!(report.archived_rows > 0);
    assert_eq!(report.shards_touched, vec!["2025-01".to_string()]);
    assert!(!report.vacuumed);

    // Hot store still has the 4 ineligible sessions (plus world's default session), but NOT s_cold.
    assert!(store.session(&s_cold).unwrap().is_none());
    assert!(store.session(&s_active).unwrap().is_some());
    assert!(store.session(&s_young).unwrap().is_some());
    assert!(store.session(&s_running).unwrap().is_some());
    assert!(store.session(&s_unknown).unwrap().is_some());

    // Archive index reflects s_cold with zero shards opened.
    assert_eq!(store.archive_open_shard_count(), 0);
    let summaries = store.list_archived_sessions(None, 0).unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].session_id, s_cold);
    assert_eq!(summaries[0].shard_id, "2025-01");
    assert_eq!(summaries[0].name.as_deref(), Some("COLD-1"));
    assert_eq!(summaries[0].repo_key.as_deref(), Some("app"));
    assert_eq!(summaries[0].checkpoint_count, 2);
    assert_eq!(summaries[0].publish_count, 1);
    assert_eq!(store.archive_open_shard_count(), 0);

    // Lazy reads recover full session, checkpoints, and publishes from the shard.
    let rec = store
        .get_archived_session(&s_cold)
        .unwrap()
        .expect("archived session");
    assert_eq!(rec.manifest.id, s_cold);
    assert_eq!(rec.manifest.ticket.as_deref(), Some("COLD-1"));
    assert_eq!(store.archive_open_shard_count(), 1);

    let cps = store.list_archived_checkpoints(&s_cold, None).unwrap();
    assert_eq!(cps.len(), 2);
    let pubs = store.list_archived_publishes(&s_cold).unwrap();
    assert_eq!(pubs.len(), 1);
    assert_eq!(pubs[0].phase, PublishPhase::Done);
    assert_eq!(store.archive_open_shard_count(), 1);

    store.close().unwrap();
}

/// Headers, entry rows and references in a store or shard.
fn lists(db: &Path) -> [i64; 3] {
    let c = ro(db);
    ["checkpoints", "overlay_entries", "checkpoint_overlay_refs"].map(|table| {
        c.query_row(&format!("SELECT count(*) FROM {table}"), (), |r| r.get(0))
            .unwrap()
    })
}

/// An entry list goes to the shard once, with the references to it, and a
/// shard from before v9 takes them too.
#[test]
fn shared_lists_are_archived_with_their_references() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"hello archive").unwrap();
    let (jan, now) = (utc_time(20_103), utc_time(20_162));
    let archive = |id: &str| {
        let s = make_session(&env, &store, id, None, jan);
        for call in ["1", "2", "3"] {
            record_cp(&store, &s, call, &blob, jan);
        }
        assert_eq!(lists(&env.db()), [3, 1, 2]);
        remove_session(&store, &s, jan);
        let report = store.archive_cold_sessions(&ArchiveConfig::default(), now);
        assert_eq!(report.unwrap().archived_sessions, 1);
        assert_eq!(lists(&env.db()), [0, 0, 0]);
        s
    };
    let shard = env.store_dir().join("archives/2025-01.db");
    let first = archive("s-firstaaa");
    assert_eq!(lists(&shard), [3, 1, 2]);

    // What a v8 archiver wrote: each list in full, and no such table.
    bare(&shard)
        .execute_batch(
            "INSERT INTO overlay_entries (session, checkpoint, path, kind, blob, from_path, mode) \
               SELECT r.session, r.checkpoint, e.path, e.kind, e.blob, e.from_path, e.mode \
               FROM checkpoint_overlay_refs r \
               JOIN overlay_entries e ON e.session = r.session AND e.checkpoint = r.source; \
             DROP TABLE checkpoint_overlay_refs; \
             PRAGMA user_version = 8;",
        )
        .unwrap();
    let headers = |s: &SessionId| store.list_archived_checkpoints(s, None).unwrap().len();
    assert_eq!(headers(&first), 3);

    let second = archive("s-secondaa");
    assert_eq!(lists(&shard), [6, 4, 2]);
    let version = ro(&shard).query_row("PRAGMA user_version", (), |r| r.get::<_, i64>(0));
    assert_eq!(version.unwrap(), 9);
    assert_eq!((headers(&first), headers(&second)), (3, 3));
    store.close().unwrap();
}

/// A crash after the shard's commit leaves the session in both files. The
/// next run writes every row and reference to the shard once.
#[test]
fn a_rerun_after_the_shard_commit_keeps_a_shared_list_once() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"hello archive").unwrap();
    let (jan, now) = (utc_time(20_103), utc_time(20_162));
    let s = make_session(&env, &store, "s-crashccc", None, jan);
    for call in ["1", "2", "3"] {
        record_cp(&store, &s, call, &blob, jan);
    }
    remove_session(&store, &s, jan);
    store.close().unwrap();
    let hot = std::fs::read(env.db()).unwrap();

    let archive = |store: &Store| {
        let report = store.archive_cold_sessions(&ArchiveConfig::default(), now);
        assert_eq!(report.unwrap().archived_sessions, 1);
        assert_eq!(lists(&env.db()), [0, 0, 0]);
    };
    let store = env.open();
    archive(&store);
    store.close().unwrap();
    // The store as it was before the hot rows went.
    for e in std::fs::read_dir(env.store_dir()).unwrap() {
        let p = e.unwrap().path();
        let db = env.db();
        let name = db.file_name().unwrap().to_str().unwrap();
        let sidecar = |f: &str| f.starts_with(name) && f != name;
        if p.file_name().unwrap().to_str().is_some_and(sidecar) {
            std::fs::remove_file(p).unwrap();
        }
    }
    std::fs::write(env.db(), &hot).unwrap();

    let store = env.open();
    assert_eq!(lists(&env.db()), [3, 1, 2]);
    archive(&store);
    assert_eq!(
        lists(&env.store_dir().join("archives/2025-01.db")),
        [3, 1, 2]
    );
    assert_eq!(store.list_archived_checkpoints(&s, None).unwrap().len(), 3);
    store.quick_check().unwrap();
    store.close().unwrap();
}

#[test]
fn archive_crash_recovery_is_idempotent() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"idempotent data").unwrap();

    let jan = utc_time(20_103); // 2025-01
    let now = utc_time(20_162);

    let s1 = make_session(&env, &store, "s-crashaaa", Some("CRASH-1"), jan);
    let cp1 = record_cp(&store, &s1, "c-crash-1", &blob, jan);
    record_pub(&store, &s1, cp1, PublishPhase::Done, jan);
    remove_session(&store, &s1, jan);

    // Archive s1 once to create the shard, then snapshot the shard bytes.
    let cfg = ArchiveConfig {
        retention_secs: 86_400,
        max_sessions_per_batch: 10,
        compact: false,
        ..ArchiveConfig::default()
    };

    // Simulate a crash after shard commit by pre-creating the shard with s1's rows
    // while s1 is STILL in hot store.db:
    let s2 = make_session(&env, &store, "s-crashbbb", Some("CRASH-2"), jan);
    remove_session(&store, &s2, jan);

    // Archive only 1 session (s1) first so the shard exists.
    let r1 = store
        .archive_cold_sessions(
            &ArchiveConfig {
                max_sessions_per_batch: 1,
                ..cfg.clone()
            },
            now,
        )
        .unwrap();
    assert_eq!(r1.archived_sessions, 1);
    assert_eq!(r1.reclaimed_candidates, 2);

    // Copy s2's session row into the shard manually to simulate a partial crash before hot DELETE.
    let shard_path = env.store_dir().join("archives").join("2025-01.db");
    {
        let sc = bare(&shard_path);
        sc.execute(
            "INSERT OR REPLACE INTO sessions (id, ticket, agent, root, lifecycle, phase, scene, created_ns, removed_ns) \
             VALUES (?1, 'CRASH-2', NULL, ?2, 'removed', NULL, NULL, ?3, ?3)",
            strata_store::sql::params![
                s2.as_str(),
                env.root.join("sessions").join("s-crashbbb").to_string_lossy().to_string(),
                (20_103i64 * 86_400) * 1_000_000_000
            ],
        )
        .unwrap();
    }

    // Re-running archive succeeds cleanly without duplicating rows!
    let r2 = store.archive_cold_sessions(&cfg, now).unwrap();
    assert_eq!(r2.archived_sessions, 1);
    assert!(store.session(&s2).unwrap().is_none());

    let stats = store.archive_stats().unwrap();
    assert_eq!(stats.shard_count, 1);
    assert_eq!(stats.session_count, 2);
    assert!(store.get_archived_session(&s1).unwrap().is_some());
    assert!(store.get_archived_session(&s2).unwrap().is_some());
    store.close().unwrap();
}

#[test]
fn open_touches_zero_shards_and_pool_enforces_lru_and_idle_eviction() {
    let env = env();
    let store = env.open();
    world(&env, &store);

    let jan = utc_time(20_103); // 2025-01
    let feb = utc_time(20_134); // 2025-02
    let mar = utc_time(20_162); // 2025-03
    let now = utc_time(20_250);

    let s1 = make_session(&env, &store, "s-janaaaaa", Some("JAN"), jan);
    remove_session(&store, &s1, jan);
    let s2 = make_session(&env, &store, "s-febaaaaa", Some("FEB"), feb);
    remove_session(&store, &s2, feb);
    let s3 = make_session(&env, &store, "s-maraaaaa", Some("MAR"), mar);
    remove_session(&store, &s3, mar);

    let report = store
        .archive_cold_sessions(
            &ArchiveConfig {
                retention_secs: 86_400,
                max_sessions_per_batch: 10,
                compact: false,
                ..ArchiveConfig::default()
            },
            now,
        )
        .unwrap();
    assert_eq!(report.archived_sessions, 3);
    assert_eq!(report.shards_touched, vec!["2025-01", "2025-02", "2025-03"]);
    store.close().unwrap();

    // Fresh open MUST open ZERO archive shards!
    let store = env.open();
    assert_eq!(store.archive_open_shard_count(), 0);
    assert_eq!(store.list_archived_sessions(None, 0).unwrap().len(), 3);
    assert_eq!(store.archive_stats().unwrap().shard_count, 3);
    assert_eq!(store.archive_open_shard_count(), 0);

    // Read-only open also opens ZERO archive shards.
    let ro = Store::open_read_only(&env.root).unwrap();
    assert_eq!(ro.archive_open_shard_count(), 0);
    assert_eq!(ro.list_archived_sessions(Some(2), 0).unwrap().len(), 2);
    assert_eq!(ro.archive_open_shard_count(), 0);
    drop(ro);

    // Configure LRU capacity = 2.
    store.configure_archive_pool(2, Duration::from_secs(300));
    assert!(store.get_archived_session(&s1).unwrap().is_some());
    assert_eq!(store.archive_open_shard_count(), 1);
    assert!(store.get_archived_session(&s2).unwrap().is_some());
    assert_eq!(store.archive_open_shard_count(), 2);
    // Reading s3 opens 2025-03 and evicts LRU (2025-01), keeping count at 2.
    assert!(store.get_archived_session(&s3).unwrap().is_some());
    assert_eq!(store.archive_open_shard_count(), 2);

    // Idle eviction closes all open shards when TTL elapsed.
    store.configure_archive_pool(2, Duration::ZERO);
    let evicted = store.evict_idle_archive_shards();
    assert_eq!(evicted, 2);
    assert_eq!(store.archive_open_shard_count(), 0);

    // Missing shard returns typed NoSuchPath without poisoning hot store.
    let jan_path = env.store_dir().join("archives").join("2025-01.db");
    fs::remove_file(&jan_path).unwrap();
    let e = store.get_archived_session(&s1).unwrap_err();
    assert_eq!(e.code, Code::NoSuchPath);
    assert!(!store.is_poisoned());

    // Corrupt shard returns typed Corrupt without poisoning hot store.
    let feb_path = env.store_dir().join("archives").join("2025-02.db");
    fs::write(&feb_path, b"not a sqlite file at all!!!").unwrap();
    let e = store.get_archived_session(&s2).unwrap_err();
    assert_eq!(e.code, Code::Corrupt);
    assert!(!store.is_poisoned());

    // Hot store still works cleanly.
    assert!(store.session(&sid()).unwrap().is_some());
    store.close().unwrap();
}

#[test]
fn maybe_compact_hot_respects_thresholds_and_vacuums() {
    let env = env();
    let store = env.open();
    world(&env, &store);
    let blob = store.put_bytes(b"compact payload").unwrap();

    let jan = utc_time(20_103);
    let now = utc_time(20_162);

    // Generate enough rows across several cold sessions so deleting them creates free pages.
    for i in 0..8 {
        let ch = (b'a' + i as u8) as char;
        let id_str = format!("s-cmpaaaa{ch}");
        let sid_i = make_session(&env, &store, &id_str, Some(&format!("CMP-{i}")), jan);
        for j in 0..25 {
            let mut entries = Vec::new();
            for k in 0..8 {
                entries.push(added(&format!("dir{j}/file{k}_{i}.txt"), &blob));
            }
            let base = gen1();
            store
                .record_checkpoint(strata_types::Checkpoint {
                    id: cid(1),
                    session: sid_i.clone(),
                    repo: repo(),
                    base,
                    at: jan,
                    reason: CheckpointReason::ToolCall {
                        id: format!("call-{i}-{j}"),
                    },
                    entries,
                })
                .unwrap();
        }
        remove_session(&store, &sid_i, jan);
    }

    let report = store
        .archive_cold_sessions(
            &ArchiveConfig {
                retention_secs: 86_400,
                max_sessions_per_batch: 20,
                compact: false,
                ..ArchiveConfig::default()
            },
            now,
        )
        .unwrap();
    assert_eq!(report.archived_sessions, 8);

    // Impossible threshold -> does NOT vacuum.
    assert!(!store.maybe_compact_hot(0.99, u64::MAX).unwrap());

    // Low threshold -> runs compaction and returns true.
    let compacted = store.maybe_compact_hot(0.0, 1).unwrap();
    assert!(
        compacted,
        "expected compaction to run after archiving bulk rows"
    );

    // Immediately re-checking should have 0 free pages -> returns false.
    assert!(!store.maybe_compact_hot(0.0, 1).unwrap());

    // Store remains readable and intact.
    assert_eq!(store.list_archived_sessions(None, 0).unwrap().len(), 8);
    store.close().unwrap();
}
