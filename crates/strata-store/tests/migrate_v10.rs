//! The v10 migration adds the fork and merge tables and changes nothing else.
mod support;

use std::collections::BTreeMap;

use strata_store::{FixedBases, ForkState, Lifecycle, ReleaseReason, SnapshotState, Store};
use support::fork::{fork, parent};
use support::snap::{K0, advance, release, session, session_id, snap};
use support::world::t;
use support::*;

/// What v10 adds, referring rows first.
const ADDED: [&str; 4] = ["merge_repos", "merges", "fork_repos", "forks"];

type Rows = BTreeMap<String, Vec<String>>;

/// Every row of every table, by table.
fn dump(env: &Env) -> Rows {
    let c = bare(&env.db());
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    names
        .into_iter()
        .map(|table| {
            let mut q = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = q.column_count().unwrap();
            let mut rows: Vec<String> = q
                .query_map([], |r| {
                    (0..columns)
                        .map(|i| r.get::<_, Value>(i).map(|v| format!("{v:?}")))
                        .collect::<Result<Vec<_>, _>>()
                        .map(|v| v.join("|"))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            rows.sort();
            (table, rows)
        })
        .collect()
}

fn schema(env: &Env) -> Vec<(String, String, Option<String>)> {
    bare(&env.db())
        .prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY type, name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn version(env: &Env) -> i64 {
    let c = bare(&env.db());
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// A v9 store with a ready snapshot, a released one and a removed session:
/// this build's store without the v10 addition, which leaves the exact v9
/// schema while v10 is the newest.
fn v9_store() -> Env {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    let cp = support::snap::checkpoint(&s, &seen, b"later");
    support::snap::ready(&s, "bbbbbbbb", &seen, cp);
    release(&s, "bbbbbbbb", ReleaseReason::Dropped, 300);
    let old = session(&env, &s, "bbbbbbbb").manifest.id;
    advance(&s, &old, Lifecycle::Active, Lifecycle::Removing);
    advance(&s, &old, Lifecycle::Removing, Lifecycle::Removed);
    s.close().unwrap();
    let drops: String = ADDED.map(|t| format!("DROP TABLE {t}; ")).concat();
    bare(&env.db())
        .execute_batch(&format!(
            "PRAGMA foreign_keys = 1; {drops}PRAGMA user_version = 9;"
        ))
        .unwrap();
    env
}

#[test]
fn v9_to_v10_keeps_every_row_and_ends_at_the_fresh_schema() {
    let env = v9_store();
    let before = dump(&env);
    assert!(!before.contains_key("forks") && before["snapshots"].len() == 2);
    env.open().close().unwrap();
    assert_eq!(version(&env), 10);

    let mut after = dump(&env);
    for table in ADDED {
        assert_eq!(after.remove(table), Some(vec![]), "{table}");
    }
    assert_eq!(after, before);

    let fresh = support::env();
    fresh.open().close().unwrap();
    assert_eq!(schema(&env), schema(&fresh));
    let c = bare(&env.db());
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    let broken = c.query_row("PRAGMA foreign_key_check", [], |_| Ok(()));
    assert!(broken.optional().unwrap().is_none());

    let backups: Vec<_> = std::fs::read_dir(env.store_dir().join("backups"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1);
    let kept: i64 = bare(&backups[0])
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 9);
}

/// The CLI may read a store its daemon has not migrated yet.
#[test]
fn a_v9_store_reads_as_one_without_forks() {
    let env = v9_store();
    let ro = Store::open_read_only(&env.root).unwrap();
    let parent = session_id("aaaaaaaa");
    assert_eq!(ro.fork_of(&parent).unwrap(), None);
    assert!(ro.forks_of(&parent).unwrap().is_empty());
    assert_eq!(ro.fixed_bases().unwrap(), FixedBases::default());
    assert!(ro.merges_into(&parent).unwrap().is_empty());
    assert!(ro.snapshot_holds(&snap("aaaaaaaa")).unwrap().is_empty());
    let preview = ro.gc_preview(K0, &[]).unwrap();
    assert_eq!(preview.sessions, ["s-bbbbbbbb"]);
    drop(ro);
    assert_eq!(version(&env), 9);
}

#[test]
fn a_migrated_store_forks_a_snapshot_it_already_had() {
    let env = v9_store();
    let s = env.open();
    let old = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
    assert_eq!(old.state, SnapshotState::Ready);
    assert!(old.startable(t(150)).is_ok());
    let made = fork(&env, &s, "cccccccc");
    assert_eq!(
        (made.state, &made.parent),
        (ForkState::Ready, &session_id("aaaaaaaa"))
    );
}
