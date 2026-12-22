//! The v9 migration adds the three snapshot tables and changes nothing else.
mod support;

use strata_store::{Lifecycle, Store};
use strata_types::{MarkByKind, MarkState};
use support::schema::{dump, schema, version};
use support::snap::{K0, advance, capture, repos, request, session_id, snap};
use support::world::*;
use support::*;

/// A v8 store: this build's store without the additions since, which leaves
/// the exact v8 schema as long as each of them can be dropped again.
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
    let c = bare(&env.db());
    c.execute_batch(DROP_V10).unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys = 1; \
             DROP TABLE snapshot_pins; \
             DROP TABLE snapshot_repos; \
             DROP TABLE snapshots; \
             PRAGMA user_version = 8;",
    )
    .unwrap();
    env
}

#[test]
fn v8_to_v10_keeps_every_row_and_ends_at_the_fresh_schema() {
    let env = v8_store();
    let before = dump(&env);
    assert!(!before.contains_key("snapshots"));
    env.open().close().unwrap();
    assert_eq!(version(&env), 10);

    let mut after = dump(&env);
    let added = ["snapshots", "snapshot_repos", "snapshot_pins"];
    for table in added.iter().chain(&PLAN_TABLES) {
        assert_eq!(after.remove(*table), Some(vec![]), "{table}");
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
