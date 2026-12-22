//! Deletes without the engine's foreign-key checks (store.md §5.1, §5.11).
//! For every deleted row the engine looks for rows that still refer to it, and
//! without an index on exactly the columns of the foreign key it reads the
//! whole table for that.
mod support;

use std::thread;
use std::time::Duration;

use strata_store::{ArchiveConfig, Seam, Store};
use strata_types::{BaseGen, TreeOid};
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

/// `cost` of having `UNRELATED` rows or just one that `what` does not concern.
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
    let scans = costs.iter().any(|(_, a, c)| *c > a + DEEPER);
    assert!(!scans, "(what, alone, crowded): {costs:?}");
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
/// with a path of its own.
fn multiply(c: &Connection, table: &str, columns: &str, of: &str, rows: usize) {
    let mut have = 1;
    for step in 'a'..='z' {
        let more = have.min(rows - have);
        if more == 0 {
            return;
        }
        let copied = columns.replace("path", &format!("path || '{step}'"));
        let q = format!(
            "INSERT INTO {table} ({columns}) SELECT {copied} FROM {table} WHERE {of} LIMIT {more}"
        );
        assert_eq!(c.execute(&q, ()).unwrap(), more);
        have += more;
    }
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
        multiply(c, "manifest_entries", columns, &of, files);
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
            multiply(c, "overlay_entries", columns, &of, unrelated);
        });
        let sids = ["s-archived", "s-deletedd"].map(|id| {
            let sid = make_session(&env, &s, id, None, utc_time(JAN));
            for call in ["1", "2"] {
                record_cp(&s, &sid, call, &blob, utc_time(JAN));
            }
            sid
        });
        remove_session(&s, &sids[0], utc_time(JAN));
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
        remove_session(&s, &sids[1], utc_time(JAN));
        s.close().unwrap();
        let gc = reads(&env, |s| {
            s.arm(small.clone());
            let r = s.gc(Duration::ZERO).unwrap();
            assert_eq!((r.sessions, r.checkpoints), (1, 2), "{r:?}");
        });
        [archive, gc]
    });
}

/// The trees of a store and how many files each has left.
fn trees(env: &Env) -> Vec<(String, i64)> {
    let q = "SELECT substr(t.tree, 1, 1), (SELECT count(*) FROM manifest_entries m \
                 WHERE m.repo = t.repo AND m.tree = t.tree) \
             FROM base_trees t ORDER BY t.tree";
    bare(&env.db())
        .prepare(q)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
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
    let left = |trees: &[(&str, i64)]| -> Vec<(String, i64)> {
        trees.iter().map(|(t, n)| (t.to_string(), *n)).collect()
    };
    let expected = [
        left(&[("2", 10), ("3", 25)]),
        left(&[("3", 25)]),
        left(&[("3", 15)]),
        left(&[("3", 5)]),
        left(&[]),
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
        ['2', '3'].into_iter().for_each(|t| tree(c, "app", t, 3))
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

fn strings(c: &Connection, q: &str, column: usize) -> Vec<String> {
    c.prepare(q)
        .unwrap()
        .query_map([], |r| r.get(column))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The columns of every index of `table` that has all of its rows.
fn indexes(c: &Connection, table: &str) -> Vec<Vec<String>> {
    let q = format!("PRAGMA index_list({table})");
    let all: Vec<(String, bool)> = c
        .prepare(&q)
        .unwrap()
        .query_map([], |r| Ok((r.get(1)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    all.iter()
        .filter(|(_, partial)| !partial)
        .map(|(index, _)| strings(c, &format!("PRAGMA index_info({index})"), 2))
        .collect()
}

/// The foreign keys that the engine can only check with a scan of the child
/// table: none of its indexes is on exactly these columns, or (which it never
/// uses one for) the table refers to itself. A partial index does not count,
/// because rows are missing from it.
const SCANNED: [&str; 12] = [
    "base_gens(repo, tree) of base_trees",
    "checkpoints(session, repo) of workspaces",
    "deps_auto(proposal) of deps_proposals",
    "deps_proposals(superseded_by) of deps_proposals",
    "dev_ports(session) of sessions",
    "manifest_entries(repo, tree) of base_trees",
    "move_intents(session, repo) of workspaces",
    "overlay_entries(session, checkpoint) of checkpoints",
    "publish_items(publish) of publishes",
    "seeds(session, repo) of workspaces",
    "sync_report(session, repo) of workspaces",
    "workspaces(session) of sessions",
];

/// A migration that adds to this list has made each delete of a parent row
/// cost a scan. Give the new key an index of its own, or delete the parent
/// with `write_deleting_no_fk` and its children in the same transaction.
#[test]
fn the_foreign_keys_that_need_a_scan_are_known() {
    let env = env();
    env.open().close().unwrap();
    let c = bare(&env.db());
    let mut scanned: Vec<String> = foreign_keys(&c)
        .iter()
        .filter(|k| k.child == k.parent || !indexes(&c, &k.child).contains(&k.from))
        .map(|k| format!("{}({}) of {}", k.child, k.from.join(", "), k.parent))
        .collect();
    scanned.sort();
    assert_eq!(scanned, SCANNED);
}
