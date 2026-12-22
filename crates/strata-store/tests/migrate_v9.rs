//! The v9 migration adds the three snapshot tables and changes nothing else.
mod support;

use std::collections::BTreeMap;

use strata_store::{Lifecycle, Store};
use strata_types::{MarkByKind, MarkState};
use support::snap::{K0, advance, capture, repos, request, session_id, snap};
use support::world::*;
use support::*;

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

/// A v8 store: this build's store without the v9 and v10 additions, which
/// leaves the exact v8 schema while v10 is the newest.
fn v8_store() -> Env {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"kept").unwrap();
    s.record_checkpoint(tool_cp("call-9", vec![added("file.txt", &blob)]))
        .unwrap();
    s.set_mark(
        &sid(),
        MarkState::Done,
        Some("ready"),
        MarkByKind::Agent,
        t(60),
    )
    .unwrap();
    let old = support::snap::session(&env, &s, "bbbbbbbb").manifest.id;
    advance(&s, &old, Lifecycle::Active, Lifecycle::Removing);
    advance(&s, &old, Lifecycle::Removing, Lifecycle::Removed);
    s.close().unwrap();
    bare(&env.db())
        .execute_batch(
            "PRAGMA foreign_keys = 1; \
             DROP TABLE merge_repos; \
             DROP TABLE merges; \
             DROP TABLE fork_repos; \
             DROP TABLE forks; \
             DROP TABLE snapshot_pins; \
             DROP TABLE snapshot_repos; \
             DROP TABLE snapshots; \
             PRAGMA user_version = 8;",
        )
        .unwrap();
    env
}

#[test]
fn v8_to_v9_keeps_every_row_and_ends_at_the_fresh_schema() {
    let env = v8_store();
    let before = dump(&env);
    assert!(!before.contains_key("snapshots"));
    env.open().close().unwrap();
    assert_eq!(version(&env), 10);

    let mut after = dump(&env);
    for table in [
        "snapshots",
        "snapshot_repos",
        "snapshot_pins",
        "forks",
        "fork_repos",
        "merges",
        "merge_repos",
    ] {
        assert_eq!(after.remove(table), Some(vec![]), "{table}");
    }
    for (table, rows) in &before {
        assert_eq!(&after[table], rows, "{table}");
    }
    assert_eq!(after.len(), before.len());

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
    assert_eq!(kept, 8);
}

/// The CLI may read a store its daemon has not migrated yet.
#[test]
fn a_v8_store_reads_as_one_without_snapshots() {
    let env = v8_store();
    let ro = Store::open_read_only(&env.root).unwrap();
    assert!(ro.snapshots(None, true).unwrap().is_empty());
    assert!(ro.snapshot(&snap("aaaaaaaa")).unwrap().is_none());
    assert!(ro.snapshot_holds(&snap("aaaaaaaa")).unwrap().is_empty());
    let preview = ro.gc_preview(K0, &[]).unwrap();
    assert_eq!(preview.sessions, ["s-bbbbbbbb"]);
    assert_eq!(preview.snapshots, 0);
    drop(ro);
    assert_eq!(version(&env), 8);
}

#[test]
fn a_migrated_store_takes_snapshots_of_its_old_sessions() {
    let env = v8_store();
    let s = env.open();
    assert!(s.session(&session_id("bbbbbbbb")).unwrap().is_some());
    let seen = s.session(&sid()).unwrap().unwrap();
    let cp = s.checkpoints(&sid(), None).unwrap()[0].id;
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    let done = s
        .finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &repos(&seen, cp))
        .unwrap();
    assert!(done.manifest.unwrap().is_complete());
}
