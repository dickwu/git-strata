//! Moving removed sessions into their shards (store.md §5.13): what goes
//! along, what a crash or a concurrent write may cost, and how gc and the
//! archiver share the store.
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use strata_store::{ArchiveBatchReport, ArchiveConfig, PublishPhase, Seam, Store};
use strata_types::{
    Batch, BlobId, Code, MarkByKind, MarkState, ReleaseGroup, RepoPath, SessionId, StrataError,
};
use support::world::*;
use support::*;

/// Days since 1970: 2025-01-15, 2025-02-15, 2025-03-15.
const JAN: u64 = 20_103;
const FEB: u64 = 20_134;
const NOW: u64 = 20_162;
/// A keep that covers every removal in these tests.
const LONG: Duration = Duration::from_secs(100 * 365 * 86_400);

fn cfg() -> ArchiveConfig {
    ArchiveConfig {
        retention_secs: 86_400,
        ..ArchiveConfig::default()
    }
}

fn pass(s: &Store) -> ArchiveBatchReport {
    s.archive_cold_sessions(&cfg(), utc_time(NOW), &|| false)
        .unwrap()
}

/// `(archived, failed)` of a pass.
fn counts(r: &ArchiveBatchReport) -> (u64, usize) {
    (r.archived_sessions, r.failed.len())
}

/// A removed session with one checkpoint of `blob`.
fn cold(env: &Env, s: &Store, id: &str, blob: &BlobId, removed: SystemTime) -> SessionId {
    let sid = make_session(env, s, id, Some(id), removed);
    record_cp(s, &sid, "call", blob, removed);
    remove_session(s, &sid, removed);
    sid
}

fn shard(env: &Env, month: &str) -> PathBuf {
    env.store_dir().join("archives").join(format!("{month}.db"))
}

fn strings(c: &Connection, q: &str) -> Vec<String> {
    c.prepare(q)
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The rows that name a session, per table, each value under its column.
fn rows_of(db: &Path, id: &SessionId) -> BTreeMap<String, BTreeSet<String>> {
    let c = bare(db);
    let mut out = BTreeMap::new();
    for t in strings(&c, "SELECT name FROM sqlite_schema WHERE type = 'table'") {
        let mut cols: Vec<String> = c
            .prepare(&format!("PRAGMA table_info({t})"))
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        cols.sort();
        let key = if t == "sessions" { "id" } else { "session" };
        if !cols.iter().any(|c| c == key) {
            continue;
        }
        let q = format!("SELECT {} FROM {t} WHERE {key} = ?1", cols.join(", "));
        let rows: BTreeSet<String> = c
            .prepare(&q)
            .unwrap()
            .query_map([id.as_str()], |r| {
                let row: Vec<String> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| Ok(format!("{c}={:?}", r.get::<_, Value>(i)?)))
                    .collect::<Result<_, strata_store::sql::Error>>()?;
                Ok(row.join(" "))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        if !rows.is_empty() {
            out.insert(t, rows);
        }
    }
    out
}

/// Give a removed session a row in every table that is archived. What only the
/// hot store has (forks, merges, snapshots) is in `merges.rs`.
fn fill_every_table(env: &Env, s: &Store, id: &str, blob: &BlobId) -> SessionId {
    let sid = make_session(env, s, id, Some("FULL"), utc_time(JAN));
    let cp = record_cp(s, &sid, "first", blob, utc_time(JAN));
    record_cp(s, &sid, "second", blob, utc_time(JAN));
    record_pub(s, &sid, cp, PublishPhase::Done, utc_time(JAN));
    let note = Some("a note");
    s.set_mark(
        &sid,
        MarkState::Done,
        note,
        MarkByKind::Agent,
        utc_time(JAN),
    )
    .unwrap();
    let (c, _gate) = raw(&env.db(), false);
    let (hex40, hex64) = ("b".repeat(40), "a".repeat(64));
    let move_and_resolution = format!(
        "INSERT INTO move_intents (session, repo, n, to_tree, to_deps, head, staging, state, started_ns) \
             VALUES ('{id}', 'app', 2, '{hex40}', '{hex64}', '{hex40}', '/staging', 'preparing', 7); \
         INSERT INTO sync_move_history VALUES ('{id}', 'app', 2, '{{\"kept\":1}}'); \
         UPDATE move_intents SET state = 'abandoned', ended_ns = 8 WHERE session = '{id}'; \
         INSERT INTO move_activity (session, repo, n, policy, m0_ns, t0_ns, root_names_json, entries, skip_json) \
             VALUES ('{id}', 'app', 2, 'agent', 1, 2, '[]', 3, '{{}}'); \
         INSERT INTO seeds VALUES ('{id}', 'app', '.env', '/src/.env', NULL, 9, 10, 11);"
    );
    c.execute_batch(&move_and_resolution).unwrap();
    remove_session(s, &sid, utc_time(JAN));
    // A removal deletes these; a row that is there nevertheless goes along.
    c.execute_batch(&format!(
        "INSERT INTO rm_attempts VALUES ('{id}', 12, 'refused', '{{}}'); \
         INSERT INTO dev_ports VALUES ('{id}', 'app', 4000); \
         INSERT INTO rebase_pending (session, repo, rev, from_tree, from_deps, reason, first_at_ns, last_at_ns, attempts, source) \
             VALUES ('{id}', 'app', 1, '{hex40}', '{hex64}', 'why', 13, 14, 15, 'main'); \
         INSERT INTO sync_report VALUES ('{id}', 'app', '{hex40}', 2, 'b.txt', 'edit', '{}', '[1]'); \
         INSERT INTO sync_report VALUES ('{id}', 'app', '{hex40}', 2, 'a.txt', 'edit', NULL, '[]');",
        blob.as_str()
    ))
    .unwrap();
    sid
}

#[test]
fn every_row_of_a_session_moves_to_its_shard() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let sid = fill_every_table(&env, &s, "s-fullaaaa", &blob);
    let before = rows_of(&env.db(), &sid);
    assert_eq!(before.len(), 15, "14 tables of its own and publish_items");
    let rows: usize = before.values().map(BTreeSet::len).sum();

    let report = pass(&s);
    assert_eq!(counts(&report), (1, 0), "{report:?}");
    assert_eq!(report.archived_rows as usize, rows - 1);
    assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), before);
    let left: Vec<String> = rows_of(&env.db(), &sid).into_keys().collect();
    assert_eq!(left, ["publish_items"], "publishes are never deleted");

    // What it refers to is in the shard as well.
    let c = bare(&shard(&env, "2025-01"));
    for t in ["base_gens", "publishes"] {
        assert_eq!(
            val(&c, &format!("SELECT count(*) FROM {t}")),
            Value::Integer(1)
        );
    }
    s.close().unwrap();
}

/// The engine does not check these deletes (`Store::write_deleting_no_fk`).
#[test]
fn no_delete_leaves_a_row_without_its_parent() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    // One checkpoint makes a transaction.
    s.arm(Seam::GcBatchRows { rows: 2 });
    let blob = s.put_bytes(b"content").unwrap();
    fill_every_table(&env, &s, "s-archived", &blob);
    assert_eq!(counts(&pass(&s)), (1, 0));
    assert_eq!(orphans(&env), [""; 0]);
    fill_every_table(&env, &s, "s-deletedd", &blob);
    let r = s.gc(Duration::ZERO).unwrap();
    assert_eq!((r.sessions, r.checkpoints), (1, 2), "{r:?}");
    assert_eq!(orphans(&env), [""; 0]);

    // One that is there is found.
    let c = bare(&env.db());
    c.execute("DELETE FROM archive_shards", ()).unwrap();
    let found = "1 archived_sessions without archive_shards";
    assert_eq!(orphans(&env), [found]);
}

/// The child dies with the copy committed and nothing deleted.
#[test]
fn a_crash_before_the_delete_neither_loses_nor_doubles_a_session() {
    if is_child() {
        let s = Store::open(&env_path("STRATA_ROOT"), &[&env_path("STRATA_CHECKOUT")]).unwrap();
        s.arm(Seam::ArchiveAbortBeforeDelete);
        pass(&s);
        let _ = std::io::stderr().write_all(b"the child did not abort\n");
        std::process::exit(3);
    }
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let sid = fill_every_table(&env, &s, "s-fullaaaa", &blob);
    s.close().unwrap();
    let before = rows_of(&env.db(), &sid);

    let vars = child_env(&env);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let name = "a_crash_before_the_delete_neither_loses_nor_doubles_a_session";
    let out = run_child(name, &vars);
    assert!(out.status.code().is_none(), "{out:?}");
    assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), before, "copied");

    let s = env.open();
    assert_eq!(rows_of(&env.db(), &sid), before);
    assert!(s.list_archived_sessions(None, 0).unwrap().is_empty());
    assert_eq!(s.archive_stats().unwrap().shard_count, 0);
    assert!(s.get_archived_session(&sid).unwrap().is_none());

    // The store changed since: the next pass must not keep the old copy.
    raw(&env.db(), false)
        .0
        .execute("UPDATE rm_attempts SET at_ns = 99", ())
        .unwrap();
    let changed = rows_of(&env.db(), &sid);
    assert_ne!(changed, before);
    assert_eq!(counts(&pass(&s)), (1, 0));
    assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), changed);
    assert!(s.session(&sid).unwrap().is_none());
    assert_eq!(s.archive_stats().unwrap().session_count, 1);
    s.close().unwrap();
}

/// What gc did up to 0.3.14, session after session, before it went on to the
/// checkpoints.
const LOSE_ENTRIES: &str = "UPDATE strata_gc_gate SET active = 1; \
     DELETE FROM overlay_entries WHERE session = 's-coldaaaa'; \
     UPDATE strata_gc_gate SET active = 0";

#[test]
fn a_session_that_changes_while_it_is_copied_waits_for_the_next_pass() {
    let changes = [
        // A row more, rows less, another value, and a reopened publish.
        "INSERT INTO rm_attempts VALUES ('s-coldaaaa', 1, 'failed', '{}')",
        LOSE_ENTRIES,
        "UPDATE publishes SET outcome = '{\"late\":true}'",
        "INSERT INTO publishes (id, phase, started_ns) VALUES (50, 'running', 1); \
         INSERT INTO publish_items VALUES (50, 0, 0, 's-coldaaaa', 'app', 1, 'a.txt')",
    ];
    for change in changes {
        let env = env();
        let s = Arc::new(env.open());
        world(&env, &s);
        let blob = s.put_bytes(b"content").unwrap();
        let sid = make_session(&env, &s, "s-coldaaaa", None, utc_time(JAN));
        let cp = record_cp(&s, &sid, "call", &blob, utc_time(JAN));
        record_pub(&s, &sid, cp, PublishPhase::Done, utc_time(JAN));
        remove_session(&s, &sid, utc_time(JAN));

        s.arm(Seam::ArchivePauseBeforeDelete);
        let run = thread::spawn({
            let s = s.clone();
            move || pass(&s)
        });
        s.wait_paused();
        raw(&env.db(), false).0.execute_batch(change).unwrap();
        let changed = rows_of(&env.db(), &sid);
        s.release();
        assert_eq!(counts(&run.join().unwrap()), (0, 0), "{change}");
        assert_eq!(rows_of(&env.db(), &sid), changed, "{change}");
        assert!(s.list_archived_sessions(None, 0).unwrap().is_empty());
        // Perhaps nobody comes back for the copy. Publishes may belong to
        // other sessions of the shard too.
        let mut copied = rows_of(&shard(&env, "2025-01"), &sid);
        copied.remove("publish_items");
        assert!(copied.is_empty(), "{change}: {copied:?}");

        let then = match change {
            LOSE_ENTRIES => (0, 1),
            c if c.contains("'running'") => (0, 0),
            _ => (1, 0),
        };
        assert_eq!(counts(&pass(&s)), then, "{change}");
        if then == (1, 0) {
            assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), changed, "{change}");
            let shown = s.list_archived_publishes(&sid).unwrap();
            let outcome = s.publishes().unwrap()[0].outcome.clone();
            assert_eq!(shown[0].outcome, outcome, "{change}");
        }
    }
}

/// Nobody may come back for it, so it must not go unnoticed.
#[test]
fn a_copy_that_cannot_be_removed_is_reported() {
    let env = env();
    let s = Arc::new(env.open());
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let sid = cold(&env, &s, "s-coldaaaa", &blob, utc_time(JAN));

    s.arm(Seam::ArchivePauseBeforeDelete);
    let run = thread::spawn({
        let s = s.clone();
        move || pass(&s)
    });
    s.wait_paused();
    let change = "INSERT INTO rm_attempts VALUES ('s-coldaaaa', 1, 'failed', '{}')";
    raw(&env.db(), false).0.execute_batch(change).unwrap();
    let writer = bare(&shard(&env, "2025-01"));
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    s.release();
    let report = run.join().unwrap();
    assert_eq!(counts(&report), (0, 1));
    assert_eq!(report.failed[0].session_id.as_deref(), Some(sid.as_str()));
    assert_eq!(report.failed[0].error.code, Code::Busy);

    // The next pass replaces the copy.
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);
    let rows = rows_of(&env.db(), &sid);
    assert_eq!(counts(&pass(&s)), (1, 0));
    assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), rows);
}

/// It must not be filed as complete, and it must not keep the others from
/// their turn either.
#[test]
fn a_session_without_all_its_entries_stays_in_the_store() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let sid = cold(&env, &s, "s-coldaaaa", &blob, utc_time(JAN));
    let whole = cold(&env, &s, "s-coldbbbb", &blob, utc_time(JAN + 1));
    let (c, _gate) = raw(&env.db(), false);
    c.execute_batch(LOSE_ENTRIES).unwrap();
    let rows = rows_of(&env.db(), &sid);
    let one = ArchiveConfig {
        max_sessions_per_batch: 1,
        ..cfg()
    };
    let next = || {
        let r = s.archive_cold_sessions(&one, utc_time(NOW), &|| false);
        r.unwrap()
    };

    let first = next();
    assert_eq!(counts(&first), (0, 1), "{first:?}");
    let f = &first.failed[0];
    assert_eq!(f.session_id.as_deref(), Some("s-coldaaaa"));
    assert_reason(&f.error, Code::Corrupt, "entries_mismatch");
    assert_eq!(counts(&next()), (1, 0), "the other one has its turn");
    assert!(s.is_archived(&whole).unwrap());
    assert_eq!(next().failed, first.failed, "and then this one again");
    assert_eq!(rows_of(&env.db(), &sid), rows);
    assert!(!s.is_archived(&sid).unwrap());

    // The next gc ends what the interrupted one began.
    s.arm(Seam::AgeFloor { secs: 0 });
    assert_eq!(s.gc(Duration::ZERO).unwrap().sessions, 1);
    assert_eq!(counts(&next()), (0, 0));
    s.close().unwrap();
}

/// A new file in its place would answer for sessions that it does not have.
#[test]
fn a_lost_shard_is_not_replaced_by_an_empty_one() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let old = cold(&env, &s, "s-janaaaaa", &blob, utc_time(JAN));
    assert_eq!(counts(&pass(&s)), (1, 0));
    let path = shard(&env, "2025-01");
    let aside = env.dir.path().join("aside.db");
    fs::rename(&path, &aside).unwrap();
    for ext in ["-wal", "-tshm", "-shm"] {
        let _ = fs::remove_file(format!("{}{ext}", path.display()));
    }

    let late = cold(&env, &s, "s-janbbbbb", &blob, utc_time(JAN));
    let feb = cold(&env, &s, "s-febaaaaa", &blob, utc_time(FEB));
    let report = pass(&s);
    assert_eq!(counts(&report), (1, 1), "{report:?}");
    let f = &report.failed[0];
    assert_eq!(f.shard_id.as_deref(), Some("2025-01"));
    assert_reason(&f.error, Code::NoSuchPath, "archive_shard_missing");
    assert!(!path.exists());
    assert!(s.is_archived(&feb).unwrap() && s.session(&late).unwrap().is_some());

    // With the file back, the month goes on.
    fs::rename(&aside, &path).unwrap();
    assert_eq!(counts(&pass(&s)), (1, 0));
    for id in [&old, &late] {
        assert!(s.get_archived_session(id).unwrap().is_some());
    }
    s.close().unwrap();
}

#[test]
fn a_damaged_shard_holds_up_only_its_own_month() {
    let garbage: &[u8] = b"this file is not a database, and it must stay as it is";
    let other_version = |p: &Path| {
        bare(p)
            .execute_batch("CREATE TABLE t (x); PRAGMA user_version = 10")
            .unwrap();
    };
    let damage: [&dyn Fn(&Path); 2] = [&|p| fs::write(p, garbage).unwrap(), &other_version];
    for damage in damage {
        let env = env();
        let s = env.open();
        world(&env, &s);
        let blob = s.put_bytes(b"content").unwrap();
        let first = cold(&env, &s, "s-janaaaaa", &blob, utc_time(JAN));
        let second = cold(&env, &s, "s-janbbbbb", &blob, utc_time(JAN));
        let feb = cold(&env, &s, "s-febaaaaa", &blob, utc_time(FEB));
        fs::create_dir(env.store_dir().join("archives")).unwrap();
        let bad = shard(&env, "2025-01");
        damage(&bad);
        let bytes = fs::read(&bad).unwrap();

        let report = pass(&s);
        assert_eq!(counts(&report), (1, 1), "{report:?}");
        let f = &report.failed[0];
        assert_eq!(
            (f.shard_id.as_deref(), &f.session_id),
            (Some("2025-01"), &None)
        );
        assert_eq!(f.error.code, Code::Corrupt, "{f:?}");
        assert_eq!(fs::read(&bad).unwrap(), bytes);
        for id in [&first, &second] {
            assert!(s.session(id).unwrap().is_some());
        }
        assert!(s.get_archived_session(&feb).unwrap().is_some());
        assert!(!s.is_poisoned());

        // With the file out of the way the month is archived after all.
        for ext in ["", "-wal", "-tshm", "-shm"] {
            let _ = fs::remove_file(format!("{}{ext}", bad.display()));
        }
        assert_eq!(counts(&pass(&s)), (2, 0));
        s.close().unwrap();
    }
}

#[test]
fn an_empty_shard_file_of_a_crash_is_filled() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let sid = cold(&env, &s, "s-janaaaaa", &blob, utc_time(JAN));
    fs::create_dir(env.store_dir().join("archives")).unwrap();
    fs::write(shard(&env, "2025-01"), b"").unwrap();
    assert_eq!(counts(&pass(&s)), (1, 0));
    assert!(s.get_archived_session(&sid).unwrap().is_some());
    s.close().unwrap();
}

/// Two archived sessions and a blob of each.
fn two_archived(env: &Env, s: &Store) -> [(SessionId, PathBuf); 2] {
    world(env, s);
    s.arm(Seam::AgeFloor { secs: 0 });
    let made = [("s-janaaaaa", JAN), ("s-febaaaaa", FEB)].map(|(id, day)| {
        let blob = s.put_bytes(id.as_bytes()).unwrap();
        let sid = cold(env, s, id, &blob, utc_time(day));
        let b = blob.as_str();
        (sid, env.store_dir().join("blobs").join(&b[..2]).join(b))
    });
    assert_eq!(counts(&pass(s)), (2, 0));
    assert!(made.iter().all(|(_, blob)| blob.exists()));
    made
}

/// `gc --store --dry-run`, then the gc itself: the same blobs.
fn gc_blobs(s: &Store, keep: Duration) -> u64 {
    let expected = s.gc_preview(keep, &[]).unwrap().blobs;
    assert_eq!(s.gc(keep).unwrap().blobs, expected);
    expected
}

/// How long ago `day` was, plus half a month.
fn keep_since(day: u64) -> Duration {
    SystemTime::now()
        .duration_since(utc_time(day - 15))
        .unwrap()
}

#[test]
fn gc_keeps_the_blobs_of_archived_sessions_for_its_own_keep() {
    let env = env();
    let s = env.open();
    let [(jan, jan_blob), (feb, feb_blob)] = two_archived(&env, &s);

    // Before, a blob was gone as soon as its session left the store.
    assert_eq!(gc_blobs(&s, LONG), 0);
    assert!(jan_blob.exists() && feb_blob.exists());

    // January is past this keep, February is not.
    assert_eq!(gc_blobs(&s, keep_since(FEB)), 1);
    assert!(!jan_blob.exists() && feb_blob.exists());
    assert_eq!(gc_blobs(&s, Duration::ZERO), 1);
    assert!(!feb_blob.exists());

    // The records outlive the contents.
    for id in [&jan, &feb] {
        assert!(s.get_archived_session(id).unwrap().is_some());
        assert_eq!(s.list_archived_checkpoints(id, None).unwrap().len(), 1);
    }
    s.close().unwrap();
}

/// A removal deletes the report. One that is there nevertheless may be the
/// only thing that names the content the session had.
#[test]
fn gc_keeps_what_the_sync_report_of_an_archived_session_names() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    s.arm(Seam::AgeFloor { secs: 0 });
    let [entry, ours] = ["entry", "ours"].map(|b| s.put_bytes(b.as_bytes()).unwrap());
    let sid = cold(&env, &s, "s-coldaaaa", &entry, utc_time(JAN));
    let (c, _gate) = raw(&env.db(), false);
    let (hex40, ours_id) = ("b".repeat(40), ours.as_str());
    c.execute_batch(&format!(
        "INSERT INTO blobs (id, size, created_ns) VALUES ('{ours_id}', 4, 1); \
         INSERT INTO sync_report VALUES ('{sid}', 'app', '{hex40}', 2, 'a.txt', 'edit', '{ours_id}', '[]')"
    ))
    .unwrap();
    assert_eq!(counts(&pass(&s)), (1, 0));
    assert!(rows_of(&env.db(), &sid).is_empty());

    assert_eq!(gc_blobs(&s, LONG), 0);
    assert_eq!(s.read_blob(&ours, 10).unwrap(), b"ours");
    assert_eq!(gc_blobs(&s, Duration::ZERO), 2);
    s.close().unwrap();
}

#[test]
fn gc_does_not_guess_what_a_damaged_shard_names() {
    let env = env();
    let s = env.open();
    let [(_, jan_blob), (_, feb_blob)] = two_archived(&env, &s);
    let bad = shard(&env, "2025-01");
    let sidecars = |p: &Path| ["", "-wal", "-tshm", "-shm"].map(|e| format!("{}{e}", p.display()));
    sidecars(&bad).iter().for_each(|p| drop(fs::remove_file(p)));
    fs::write(&bad, b"not a database").unwrap();

    let failed =
        |e: StrataError| assert!(format!("{e:?}").contains("archive_shard_corrupt"), "{e:?}");
    failed(s.gc_preview(LONG, &[]).unwrap_err());
    failed(s.gc(LONG).unwrap_err());
    assert!(jan_blob.exists() && feb_blob.exists());
    assert!(!s.is_poisoned());

    // Nothing that is needed is unknown with a keep that January is past.
    assert_eq!(gc_blobs(&s, keep_since(FEB)), 1);
    assert!(!jan_blob.exists() && feb_blob.exists());

    // A shard that is gone names nothing any more (closed first: the pool
    // would go on reading the deleted file).
    s.configure_archive_pool(0, Duration::ZERO);
    sidecars(&shard(&env, "2025-02"))
        .iter()
        .for_each(|p| drop(fs::remove_file(p)));
    fs::remove_file(&bad).unwrap();
    assert_eq!(gc_blobs(&s, LONG), 1);
    assert!(!feb_blob.exists());
    s.close().unwrap();
}

#[test]
fn a_pass_ends_at_its_limit_and_when_it_is_stopped() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    for id in ["s-colda", "s-coldb", "s-coldc", "s-coldd", "s-colde"] {
        cold(&env, &s, &format!("{id}aaa"), &blob, utc_time(JAN));
    }
    let archived = |max: usize, stop: strata_store::Stop<'_>| {
        let config = ArchiveConfig {
            max_sessions_per_batch: max,
            ..cfg()
        };
        let r = s
            .archive_cold_sessions(&config, utc_time(NOW), stop)
            .unwrap();
        assert!(r.failed.is_empty(), "{r:?}");
        (r.reclaimed_candidates, r.archived_sessions)
    };
    assert_eq!(archived(2, &|| false), (5, 2));
    assert_eq!(archived(0, &|| false), (3, 0));
    assert_eq!(archived(50, &|| true), (3, 0));
    let asked = AtomicU64::new(0);
    let after_one = || asked.fetch_add(1, Ordering::SeqCst) >= 1;
    assert_eq!(archived(50, &after_one), (3, 1));
    assert_eq!(archived(50, &|| false), (2, 2));
    assert_eq!(s.archive_stats().unwrap().session_count, 5);
    s.close().unwrap();
}

/// A large session is copied and deleted in many transactions. What a stop
/// (or a crash) leaves in the store can be read, and a later pass ends it.
fn moves_in_small_transactions(content: fn(&str) -> &str, passes: &[(u64, u64, &[u64])]) {
    let env = env();
    let s = env.open();
    world(&env, &s);
    // Two of these checkpoints make a transaction.
    s.arm(Seam::GcBatchRows { rows: 4 });
    let sid = make_session(&env, &s, "s-largeaaa", None, utc_time(JAN));
    for call in ["1", "2", "3", "4", "5"] {
        let blob = s.put_bytes(content(call).as_bytes()).unwrap();
        record_cp(&s, &sid, call, &blob, utc_time(JAN));
    }
    remove_session(&s, &sid, utc_time(JAN));
    let before = rows_of(&env.db(), &sid);

    // A pass that is stopped at its `n`th question.
    let pass_until = |n: u64| {
        let asked = AtomicU64::new(0);
        let stop = || asked.fetch_add(1, Ordering::SeqCst) == n;
        let r = s
            .archive_cold_sessions(&cfg(), utc_time(NOW), &stop)
            .unwrap();
        let left: Vec<u64> = s
            .checkpoints(&sid, None)
            .unwrap()
            .iter()
            .map(|c| s.checkpoint(&sid, c.id).expect("whole").id.into())
            .collect();
        assert_eq!(orphans(&env), [""; 0]);
        (counts(&r), left, s.is_archived(&sid).unwrap())
    };
    let mut indexed = false;
    for (until, archived, left) in passes {
        indexed |= *archived == 1;
        assert_eq!(pass_until(*until), ((*archived, 0), left.to_vec(), indexed));
        if indexed {
            // A part of it is still in the store.
            assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), before);
            s.quick_check().unwrap();
        } else {
            // Stopped between two transactions of the copy.
            assert_eq!(rows_of(&env.db(), &sid), before);
        }
    }
    assert!(s.session(&sid).unwrap().is_some());

    assert_eq!(counts(&pass(&s)), (0, 0));
    assert!(rows_of(&env.db(), &sid).is_empty());
    assert_eq!(rows_of(&shard(&env, "2025-01"), &sid), before);
    let stats = s.archive_stats().unwrap();
    let rows = before.values().map(BTreeSet::len).sum::<usize>() as u64;
    assert_eq!((stats.session_count, stats.row_count), (1, rows));
    s.close().unwrap();
}

#[test]
fn a_large_session_moves_in_small_transactions() {
    let passes: [(u64, u64, &[u64]); 4] = [
        (1, 0, &[1, 2, 3, 4, 5]),
        (2, 0, &[1, 2, 3, 4, 5]),
        (3, 1, &[3, 4, 5]),
        (1, 0, &[5]),
    ];
    moves_in_small_transactions(|call| call, &passes);
}

/// The first checkpoint has the list of all of them, so it goes with the last.
#[test]
fn a_large_session_with_a_shared_list_moves_in_small_transactions() {
    let passes: [(u64, u64, &[u64]); 2] = [(1, 0, &[1, 2, 3, 4, 5]), (2, 1, &[1, 4, 5])];
    moves_in_small_transactions(|_| "content", &passes);
}

#[test]
fn a_gc_and_a_pass_take_turns() {
    let env = env();
    let s = Arc::new(env.open());
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let ids =
        ["s-colda", "s-coldb"].map(|id| cold(&env, &s, &format!("{id}aaa"), &blob, utc_time(JAN)));
    let gc = |s: &Arc<Store>| {
        let s = s.clone();
        thread::spawn(move || s.gc(LONG).unwrap())
    };

    // During a gc no pass begins.
    s.arm(Seam::GcPauseBeforeRows);
    let run = gc(&s);
    s.wait_paused();
    let e = s
        .archive_cold_sessions(&cfg(), utc_time(NOW), &|| false)
        .unwrap_err();
    assert_reason(&e, Code::Busy, "gc_running");
    s.release();
    run.join().unwrap();
    assert!(ids.iter().all(|id| s.session(id).unwrap().is_some()));

    // A gc waits for the session that is being moved, not for the pass.
    s.arm(Seam::ArchivePauseBeforeDelete);
    let archiver = thread::spawn({
        let s = s.clone();
        move || pass(&s)
    });
    s.wait_paused();
    let run = gc(&s);
    thread::sleep(Duration::from_millis(200));
    assert!(!run.is_finished());
    s.release();
    run.join().unwrap();
    let archived = archiver.join().unwrap().archived_sessions;
    assert!((1..=2).contains(&archived), "{archived}");
    pass(&s);
    assert_eq!(s.archive_stats().unwrap().session_count, 2);
}

/// A lost shard after the delete would be a lost session.
#[test]
fn a_shard_is_on_disk_before_its_rows_leave_the_store() {
    let env = env();
    let s = Arc::new(env.open());
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let sid = cold(&env, &s, "s-coldaaaa", &blob, utc_time(JAN));
    s.arm(Seam::ArchivePauseBeforeDelete);
    let run = thread::spawn({
        let s = s.clone();
        move || pass(&s)
    });
    s.wait_paused();
    let path = fs::canonicalize(shard(&env, "2025-01")).unwrap();
    let synced = s.wal_syncs(&path);
    assert!(
        synced.wal_full >= 2,
        "the tables and the session: {synced:?}"
    );
    assert_eq!(synced.wal_normal, 0, "a plain fsync is not enough on macOS");
    assert!(s.session(&sid).unwrap().is_some());
    s.release();
    assert_eq!(counts(&run.join().unwrap()), (1, 0));
    assert_eq!(s.wal_syncs(&path).wal_normal, 0);
}

#[test]
fn an_archived_session_is_not_replaced_by_one_with_its_id() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let id = cold(&env, &s, "s-coldaaaa", &blob, utc_time(JAN));
    assert!(!s.is_archived(&id).unwrap());
    assert_eq!(counts(&pass(&s)), (1, 0));
    assert!(s.is_archived(&id).unwrap());
    let old = s.get_archived_session(&id).unwrap().unwrap();

    make_session(&env, &s, id.as_str(), Some("ANOTHER"), utc_time(FEB));
    remove_session(&s, &id, utc_time(FEB));
    let report = pass(&s);
    assert_eq!((report.reclaimed_candidates, counts(&report)), (0, (0, 0)));
    assert_eq!(s.get_archived_session(&id).unwrap().unwrap(), old);
    let kept = s.session(&id).unwrap().unwrap();
    assert_eq!(kept.manifest.ticket.as_deref(), Some("ANOTHER"));
    s.close().unwrap();
}

#[test]
fn the_sessions_of_one_publish_move_one_by_one() {
    for second_day in [JAN + 5, FEB] {
        let env = env();
        let s = env.open();
        world(&env, &s);
        let blob = s.put_bytes(b"content").unwrap();
        let ids = [("s-pubaaaaa", JAN), ("s-pubbbbbb", second_day)];
        let sids = ids.map(|(id, day)| {
            let sid = make_session(&env, &s, id, None, utc_time(day));
            record_cp(&s, &sid, "call", &blob, utc_time(day));
            sid
        });
        let batch = |sid: &SessionId| Batch {
            session: sid.clone(),
            repo: repo(),
            checkpoint: cid(1),
            paths: vec![RepoPath::try_from("a.txt".to_string()).unwrap()],
        };
        let group = ReleaseGroup {
            id: 0,
            batches: sids.iter().map(batch).collect(),
        };
        let p = s.record_publish(&group, utc_time(JAN)).unwrap();
        let (from, to) = (PublishPhase::Running, PublishPhase::Done);
        assert!(
            s.set_publish_phase(p, from, to, None, utc_time(JAN))
                .unwrap()
        );
        for (sid, (_, day)) in sids.iter().zip(ids) {
            remove_session(&s, sid, utc_time(day));
        }
        let one = ArchiveConfig {
            max_sessions_per_batch: 1,
            ..cfg()
        };
        for n in 1..=2 {
            let r = s
                .archive_cold_sessions(&one, utc_time(NOW), &|| false)
                .unwrap();
            assert_eq!(counts(&r), (1, 0), "{r:?}");
            for sid in &sids[..n] {
                let shown = s.list_archived_publishes(sid).unwrap();
                assert_eq!(shown.len(), 1);
                assert_eq!(shown[0].group.batches.len(), 2, "both sessions of it");
                assert!(s.get_archived_session(sid).unwrap().is_some());
            }
        }
        // It may still change, long after its sessions are gone.
        let (c, _gate) = raw(&env.db(), false);
        c.execute_batch("UPDATE publishes SET outcome = '{\"late\":true}'")
            .unwrap();
        for sid in &sids {
            let shown = s.list_archived_publishes(sid).unwrap();
            assert_eq!(shown[0].outcome.as_ref().unwrap()["late"], true);
        }
        s.close().unwrap();
    }
}

#[test]
fn a_copy_that_does_not_match_the_store_is_refused() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    cold(&env, &s, "s-coldaaaa", &blob, utc_time(JAN));
    assert_eq!(counts(&pass(&s)), (1, 0));
    // The shard has another generation under the id the next session uses.
    bare(&shard(&env, "2025-01"))
        .execute("UPDATE base_gens SET created_ns = created_ns + 1", ())
        .unwrap();
    let sid = cold(&env, &s, "s-coldbbbb", &blob, utc_time(JAN));
    let rows = rows_of(&env.db(), &sid);

    let report = pass(&s);
    assert_eq!(counts(&report), (0, 1), "{report:?}");
    let f = &report.failed[0];
    assert_eq!(f.session_id.as_deref(), Some("s-coldbbbb"));
    assert_reason(&f.error, Code::Unknown, "archive_verify");
    assert_eq!(detail(&f.error, "table").unwrap(), "base_gens");
    assert_eq!(rows_of(&env.db(), &sid), rows);
    assert!(
        rows_of(&shard(&env, "2025-01"), &sid).is_empty(),
        "taken back"
    );
    assert!(!s.is_archived(&sid).unwrap());
    s.close().unwrap();
}
