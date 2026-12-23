//! How gc and the archiver delete rows (store.md §5.11): without the engine's
//! foreign-key checks, and without keeping other writers waiting. For every
//! deleted row the engine looks for rows that still refer to it, and without an
//! index on exactly the columns of the foreign key it reads the whole table for
//! that.
mod support;

use std::thread;
use std::time::{Duration, Instant, SystemTime};

use strata_store::{ArchiveConfig, GcReport, ReleaseReason, Result, Seam, Store};
use strata_types::{BaseGen, BlobId, Checkpoint, CheckpointReason, SessionId, TreeOid};
use support::snap;
use support::world::*;
use support::*;

/// Rows that a delete has no business reading.
const UNRELATED: usize = 50_000;
/// Reads that the deeper trees of a larger table may add. A scan of
/// `UNRELATED` rows takes more than a thousand.
const DEEPER: u64 = 50;
/// Days since 1970: 2025-01-15 and 2025-03-15.
const JAN: u64 = 20_103;
const NOW: u64 = 20_162;

/// Reads of the database that `act` causes with nothing cached. The store was
/// closed properly: its WAL is empty, so that no checkpoint adds to them.
fn reads(env: &Env, act: impl FnOnce(&Store)) -> u64 {
    let s = env.open();
    let before = s.db_reads();
    act(&s);
    let reads = s.db_reads() - before;
    s.close().unwrap();
    reads
}

/// `cost(n)`: the reads of each `what` next to `n` unrelated rows.
#[track_caller]
fn assert_no_scan<const N: usize>(what: [&str; N], cost: impl Fn(usize) -> [u64; N] + Sync) {
    let (alone, crowded) = thread::scope(|sc| {
        let alone = sc.spawn(|| cost(1));
        let crowded = cost(UNRELATED);
        (alone.join().unwrap(), crowded)
    });
    let costs: Vec<_> = (0..N).map(|i| (what[i], alone[i], crowded[i])).collect();
    for (what, alone, crowded) in &costs {
        println!("{what}: {alone} reads, {crowded} next to {UNRELATED} unrelated rows");
    }
    let bounded = costs.iter().all(|(_, a, c)| *a > 0 && *c <= a + DEEPER);
    assert!(bounded, "(what, alone, crowded): {costs:?}");
}

/// Write many rows past the store: all at once, unchecked and unsynced, which
/// is much faster.
fn fill(env: &Env, rows: impl FnOnce(&Connection)) {
    let c = connect(&env.db());
    c.execute_batch("PRAGMA synchronous = OFF; PRAGMA ignore_check_constraints = ON; BEGIN")
        .unwrap();
    rows(&c);
    c.execute_batch("COMMIT").unwrap();
}

/// Copy the one row of `table` that matches `of` until there are `rows`, each
/// with a `key` of its own.
fn multiply(c: &Connection, table: &str, columns: &str, key: &str, of: &str, rows: usize) {
    let mut have = 1;
    for step in 'a'..='z' {
        let more = have.min(rows - have);
        if more == 0 {
            return;
        }
        let copied = columns.replacen(key, &format!("{key} || '{step}'"), 1);
        let q = format!(
            "INSERT INTO {table} ({columns}) SELECT {copied} FROM {table} WHERE {of} LIMIT {more}"
        );
        assert_eq!(c.execute(&q, ()).unwrap(), more);
        have += more;
    }
}

/// A checkpoint with a list of its own: checkpoints with the same entries
/// share one, which is deleted with the last of them.
fn record_own(s: &Store, id: &SessionId, call: &str) {
    let blob = s.put_bytes(call.as_bytes()).unwrap();
    record_cp(s, id, call, &blob, utc_time(JAN));
}

/// A tree of `files` files, and no generation that uses it.
fn tree(c: &Connection, repo: &str, digit: char, files: usize) {
    let (tree, blob) = (digit.to_string().repeat(40), "b".repeat(64));
    let row = format!("INSERT INTO base_trees VALUES ('{repo}', '{tree}', {files}, 1)");
    c.execute(&row, ()).unwrap();
    if files > 0 {
        let file = format!(
            "INSERT INTO manifest_entries VALUES ('{repo}', '{tree}', 'f', '{blob}', 33188, 1)"
        );
        c.execute(&file, ()).unwrap();
        let columns = "repo, tree, path, blob, mode, size";
        let of = format!("repo = '{repo}' AND tree = '{tree}'");
        multiply(c, "manifest_entries", columns, "path", &of, files);
    }
}

#[test]
fn deleting_a_small_tree_does_not_read_the_other_trees() {
    assert_no_scan(["gc_repo of one small tree"], |unrelated| {
        let env = env();
        let s = env.open();
        fill(&env, |c| {
            tree(c, "other", '9', unrelated);
            tree(c, "app", '1', 20);
        });
        s.close().unwrap();
        [reads(&env, |s| {
            let r = s.gc_repo(&repo(), Duration::ZERO).unwrap();
            assert_eq!(r.base_trees, 1, "{r:?}");
        })]
    });
}

#[test]
fn deleting_a_small_session_does_not_read_the_other_sessions() {
    let what = ["archiving two checkpoints", "gc of two checkpoints"];
    // One of them makes a transaction.
    let small = Seam::GcBatchRows { rows: 2 };
    assert_no_scan(what, |unrelated| {
        let env = env();
        let s = env.open();
        world(&env, &s);
        let blob = s.put_bytes(b"content").unwrap();
        record_cp(&s, &sid(), "large", &blob, utc_time(JAN));
        fill(&env, |c| {
            let columns = "session, checkpoint, path, kind, blob, from_path, mode";
            let of = format!("session = '{}'", sid());
            multiply(c, "overlay_entries", columns, "path", &of, unrelated);
        });
        let [to_archive, to_gc] = ["s-archived", "s-deletedd"].map(|id| {
            let sid = make_session(&env, &s, id, None, utc_time(JAN));
            for call in ["1", "2"] {
                record_own(&s, &sid, call);
            }
            sid
        });
        remove_session(&s, &to_archive, utc_time(JAN));
        s.close().unwrap();
        let archive = reads(&env, |s| {
            s.arm(small.clone());
            let cfg = ArchiveConfig {
                retention_secs: 86_400,
                compact: false,
                ..ArchiveConfig::default()
            };
            let r = s
                .archive_cold_sessions(&cfg, utc_time(NOW), &|| false)
                .unwrap();
            assert_eq!((r.archived_sessions, r.failed.len()), (1, 0), "{r:?}");
        });
        let s = env.open();
        remove_session(&s, &to_gc, utc_time(JAN));
        s.close().unwrap();
        let gc = reads(&env, |s| {
            s.arm(small.clone());
            let r = s.gc(Duration::ZERO).unwrap();
            assert_eq!((r.sessions, r.checkpoints), (1, 2), "{r:?}");
        });
        [archive, gc]
    });
}

/// Run `f` without trigger `name`.
fn without_trigger(c: &Connection, name: &str, f: impl FnOnce()) {
    let q = format!("SELECT sql FROM sqlite_schema WHERE name = '{name}'");
    let trigger: Vec<String> = query(c, &q, |r| r.get(0));
    c.execute_batch(&format!("DROP TRIGGER {name}")).unwrap();
    f();
    c.execute_batch(&trigger[0]).unwrap();
}

#[test]
fn deleting_the_records_of_a_snapshot_does_not_read_the_others() {
    let what = ["gc of a released snapshot", "gc of a session that has one"];
    assert_no_scan(what, |unrelated| {
        let env = env();
        let s = env.open();
        let [other, live, gone] = ["otherrrr", "liveeeee", "goneeeee"].map(|id| {
            let seen = snap::session(&env, &s, id);
            let cp = snap::checkpoint(&s, &seen, id.as_bytes());
            snap::ready(&s, id, &seen, cp);
            seen.manifest.id
        });
        snap::release(&s, "liveeeee", ReleaseReason::Dropped, 300);
        fill(&env, |c| {
            // They are larger than the rows of the other tables.
            let (rows, of) = (unrelated.div_ceil(5), format!("session = '{other}'"));
            let columns = "snapshot, session, repo, tracked, generation, head, base_tree, \
                           base_deps, checkpoint, uncaptured, deps";
            without_trigger(c, "snapshot_repos_insert_guard", || {
                multiply(c, "snapshot_repos", columns, "repo", &of, rows)
            });
        });
        s.close().unwrap();
        let records = |id: &SessionId| -> i64 {
            let q = format!("SELECT count(*) FROM snapshot_repos WHERE session = '{id}'");
            query(&bare(&env.db()), &q, |r| r.get(0))[0]
        };
        let released = reads(&env, |s| {
            let r = s.gc(Duration::ZERO).unwrap();
            assert_eq!((r.sessions, r.snapshots), (0, 1), "{r:?}");
        });
        assert_eq!((records(&live), records(&gone)), (0, 2));
        let s = env.open();
        // Too young to go without its session.
        let id = snap::snap("goneeeee");
        s.begin_release(&id, ReleaseReason::Dropped).unwrap();
        s.finish_release(&id, SystemTime::now()).unwrap();
        remove_session(&s, &gone, utc_time(JAN));
        s.close().unwrap();
        let session = reads(&env, |s| {
            let keep = utc_time(NOW).elapsed().unwrap();
            let r = s.gc(keep).unwrap();
            assert_eq!((r.sessions, r.snapshots), (1, 1), "{r:?}");
        });
        assert_eq!(records(&gone), 0);
        assert_eq!(orphans(&env), [""; 0]);
        [released, session]
    });
}

/// The trees of a store and how many files each has left.
fn trees(env: &Env) -> Vec<(char, i64)> {
    let q = "SELECT substr(t.tree, 1, 1), (SELECT count(*) FROM manifest_entries m \
                 WHERE m.repo = t.repo AND m.tree = t.tree) \
             FROM base_trees t ORDER BY t.tree";
    query(&bare(&env.db()), q, |r| {
        let digit: String = r.get(0)?;
        Ok((digit.parse().unwrap(), r.get(1)?))
    })
}

#[test]
fn a_tree_goes_with_the_last_of_its_files() {
    let env = env();
    let s = env.open();
    fill(&env, |c| {
        for (digit, files) in [('1', 0), ('2', 10), ('3', 25)] {
            tree(c, "app", digit, files);
        }
    });
    s.arm(Seam::GcBatchRows { rows: 10 });
    (1..=5).for_each(|n| s.arm(Seam::GcPauseAfterBatch { n }));
    let seen: Vec<_> = thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc_repo(&repo(), Duration::ZERO));
        let after_each = (1..=5).map(|_| {
            s.wait_paused();
            let left = trees(&env);
            s.release();
            left
        });
        let seen = after_each.collect();
        assert_eq!(gc.join().unwrap().unwrap().base_trees, 3);
        seen
    });
    let expected = [
        vec![('2', 10), ('3', 25)],
        vec![('3', 25)],
        vec![('3', 15)],
        vec![('3', 5)],
        vec![],
    ];
    assert_eq!(seen, expected);
    assert_eq!(orphans(&env), [""; 0]);
}

/// The engine would have refused to delete it.
#[test]
fn a_tree_that_is_used_again_during_a_gc_stays() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    fill(&env, |c| {
        for digit in ['2', '3'] {
            tree(c, "app", digit, 3);
        }
    });
    let again = BaseGen {
        tree: TreeOid::try_from("3".repeat(40)).unwrap(),
        ..gen1()
    };
    let files = s.manifest(&again.repo, &again.tree).unwrap().unwrap();
    s.arm(Seam::GcPauseAfterBatch { n: 1 });
    thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc_repo(&repo(), Duration::ZERO));
        s.wait_paused();
        s.record_base_gen(&again, &files, utc_time(JAN)).unwrap();
        s.release();
        assert_eq!(gc.join().unwrap().unwrap().base_trees, 1);
    });
    let kept = s.manifest(&again.repo, &again.tree).unwrap();
    assert_eq!(kept, Some(files));
    assert_eq!(orphans(&env), [""; 0]);
}

/// The columns of every index of `table` that has all of its rows.
fn indexes(c: &Connection, table: &str) -> Vec<Vec<String>> {
    let q = format!("PRAGMA index_list({table})");
    let all: Vec<(String, bool)> = query(c, &q, |r| Ok((r.get(1)?, r.get(4)?)));
    all.iter()
        .filter(|(_, partial)| !partial)
        .map(|(index, _)| query(c, &format!("PRAGMA index_info({index})"), |r| r.get(2)))
        .collect()
}

/// The foreign keys that the engine can only check with a scan of the child
/// table: none of its indexes is on exactly these columns, or the table refers
/// to itself, for which the engine never uses an index. A partial index does
/// not count: this version of the engine uses the one of `move_intents`, and
/// overlooks the rows that are not in it.
const SCANNED: [&str; 19] = [
    "base_gens(repo, tree) of base_trees",
    "checkpoints(session, repo) of workspaces",
    "deps_auto(proposal) of deps_proposals",
    "deps_proposals(superseded_by) of deps_proposals",
    "dev_ports(session) of sessions",
    "fork_repos(session) of forks",
    "manifest_entries(repo, tree) of base_trees",
    "merge_repos(merge_id) of merges",
    "merge_repos(parent, repo) of workspaces",
    "merges(parent) of sessions",
    "move_intents(session, repo) of workspaces",
    "overlay_entries(session, checkpoint) of checkpoints",
    "publish_items(publish) of publishes",
    "seeds(session, repo) of workspaces",
    "snapshot_pins(snapshot, session) of snapshots",
    "snapshot_repos(snapshot, session) of snapshots",
    "snapshots(session) of sessions",
    "sync_report(session, repo) of workspaces",
    "workspaces(session) of sessions",
];

/// A migration that adds to this list has made each delete of a parent row
/// cost a scan. Give the new key an index of its own, or delete the parent
/// with `write_deleting_no_fk` and its children in the same transaction.
/// Nothing checks the deletes that are done that way already, so they have to
/// know every child: `HOT_TABLES` and `SESSION_TABLES` have a test of their own,
/// and `delete_tree` and `delete_snapshots` in gc.rs handle the tables below.
#[test]
fn the_foreign_keys_that_need_a_scan_are_known() {
    let env = env();
    env.open().close().unwrap();
    let c = bare(&env.db());
    let keys = foreign_keys(&c);
    let children = |parent: &str| -> Vec<&str> {
        let of_parent = keys.iter().filter(|k| k.parent == parent);
        of_parent.map(|k| k.child.as_str()).collect()
    };
    assert_eq!(children("base_trees"), ["base_gens", "manifest_entries"]);
    assert_eq!(children("snapshots"), ["snapshot_pins", "snapshot_repos"]);

    let mut scanned: Vec<String> = keys
        .iter()
        .filter(|k| k.child == k.parent || !indexes(&c, &k.child).contains(&k.from))
        .map(|k| format!("{}({}) of {}", k.child, k.from.join(", "), k.parent))
        .collect();
    scanned.sort();
    assert_eq!(scanned, SCANNED);
}

/// The transactions of a gc follow each other closely, and the lock they take
/// is not fair: a write that waits for it would mostly lose.
#[test]
fn a_write_that_waits_goes_before_the_next_batch() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let old = make_session(&env, &s, "s-deletedd", None, utc_time(JAN));
    for call in ["1", "2", "3", "4"] {
        record_own(&s, &old, call);
    }
    remove_session(&s, &old, utc_time(JAN));
    // One of them makes a transaction.
    s.arm(Seam::GcBatchRows { rows: 2 });
    s.arm(Seam::GcPauseAfterBatch { n: 1 });
    thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc(Duration::ZERO));
        s.wait_paused();
        // The second batch stops with the lock in its hand.
        s.arm(Seam::PauseBeforeCommit);
        s.arm(Seam::GcPauseAfterBatch { n: 3 });
        s.release();
        s.wait_paused();
        let write = sc.spawn(|| record_cp(&s, &sid(), "call", &blob, utc_time(JAN)));
        let begun = Instant::now();
        while s.waiting_writers() == 0 {
            assert!(begun.elapsed() < Duration::from_secs(60), "nobody waits");
            thread::sleep(Duration::from_millis(1));
        }
        s.release();
        s.wait_paused();
        assert_eq!(checkpoints_left(&s, &sid()), [1]);
        assert_eq!(checkpoints_left(&s, &old), [1]);
        s.release();
        write.join().unwrap();
        assert_eq!(gc.join().unwrap().unwrap().sessions, 1);
    });
}

/// How many files each checkpoint has that session `id` has left. Reading one
/// that lacks some of them is an error.
fn checkpoints_left(s: &Store, id: &SessionId) -> Vec<usize> {
    let left = s.checkpoints(id, None).unwrap();
    left.iter()
        .map(|c| s.checkpoint(id, c.id).unwrap().entries.len())
        .collect()
}

/// A checkpoint of `files` files.
fn large_cp(s: &Store, id: &SessionId, blob: &BlobId, files: usize) {
    let cp = Checkpoint {
        id: cid(1),
        session: id.clone(),
        repo: repo(),
        base: gen1(),
        at: utc_time(JAN),
        reason: CheckpointReason::Manual {
            message: "large".into(),
        },
        entries: (0..files).map(|i| added(&format!("f{i}"), blob)).collect(),
    };
    s.record_checkpoint(cp).unwrap();
}

/// Run `gc`, and `act` while it pauses after its first transaction.
fn after_one_batch(s: &Store, gc: fn(&Store) -> Result<GcReport>, act: impl FnOnce()) -> GcReport {
    s.arm(Seam::GcPauseAfterBatch { n: 1 });
    thread::scope(|sc| {
        let gc = sc.spawn(|| gc(s));
        s.wait_paused();
        act();
        s.release();
        gc.join().unwrap().unwrap()
    })
}

#[test]
fn a_run_begins_with_a_thousand_rows_and_whole_checkpoints() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let [archived, deleted] = ["s-archived", "s-deletedd"].map(|id| {
        let id = make_session(&env, &s, id, None, utc_time(JAN));
        for files in [700, 701, 1_500, 10] {
            large_cp(&s, &id, &blob, files);
        }
        id
    });
    fill(&env, |c| tree(c, "app", '2', 2_500));

    let r = after_one_batch(
        &s,
        |s| s.gc_repo(&repo(), Duration::ZERO),
        || assert_eq!(trees(&env), [('1', 0), ('2', 1_500)]),
    );
    assert_eq!(r.base_trees, 1, "{r:?}");
    remove_session(&s, &deleted, utc_time(JAN));
    let r = after_one_batch(
        &s,
        |s| s.gc(Duration::ZERO),
        || assert_eq!(checkpoints_left(&s, &deleted), [1_500, 10]),
    );
    assert_eq!(r.sessions, 1, "{r:?}");

    // The first rows go together with the entry in the index of the archive.
    remove_session(&s, &archived, utc_time(JAN));
    let cfg = ArchiveConfig {
        retention_secs: 86_400,
        ..ArchiveConfig::default()
    };
    let begun = || s.is_archived(&archived).unwrap();
    s.archive_cold_sessions(&cfg, utc_time(NOW), &begun)
        .unwrap();
    assert_eq!(checkpoints_left(&s, &archived), [1_500, 10]);
}

/// It holds the lock of its repo, and commands give up on that after 30 s.
#[test]
fn a_gc_of_one_repo_hurries_after_ten_seconds() {
    let env = env();
    let s = env.open();
    fill(&env, |c| tree(c, "app", '2', 8_000));
    // Without hurry it deletes 1,000 files, at most 2,000 and at most 4,000,
    // so it gets to a fourth batch, where nobody releases it.
    s.arm(Seam::GcPauseAfterBatch { n: 4 });
    let r = after_one_batch(
        &s,
        |s| s.gc_repo(&repo(), Duration::ZERO),
        || thread::sleep(Duration::from_secs(10)),
    );
    assert_eq!(r.base_trees, 1, "{r:?}");
}

/// Every put and checkpoint waits until a gc is done with the blobs.
#[test]
fn what_everybody_waits_for_is_deleted_in_large_batches() {
    let env = env();
    let s = env.open();
    fill(&env, |c| {
        let q = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1500) \
                 INSERT INTO blobs SELECT printf('%064d', i), 1, 1 FROM n";
        assert_eq!(c.execute(q, ()).unwrap(), 1_500);
    });
    let r = after_one_batch(
        &s,
        |s| s.gc(Duration::ZERO),
        || {
            let blobs = "SELECT count(*) FROM blobs";
            let left: Vec<i64> = query(&bare(&env.db()), blobs, |r| r.get(0));
            assert_eq!(left, [0]);
        },
    );
    assert_eq!(r.blobs, 1_500, "{r:?}");
}
