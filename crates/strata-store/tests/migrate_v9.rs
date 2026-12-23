//! The v9 migration adds `checkpoint_overlay_refs` and the three snapshot
//! tables, and changes nothing else: the lists a v8 store holds stay where
//! they are, each in full (store.md §4.4d), and no session gets a snapshot.
mod support;

use std::collections::BTreeMap;

use strata_store::{Lifecycle, Store};
use strata_types::{Checkpoint, EntryKind, MarkByKind, MarkState, OverlayEntry};
use support::snap::{K0, advance, capture, repos, request, session_id, snap};
use support::world::*;
use support::*;

const NEW_TABLES: [&str; 4] = [
    "checkpoint_overlay_refs",
    "snapshots",
    "snapshot_repos",
    "snapshot_pins",
];

fn texts(env: &Env, query: &str) -> Vec<String> {
    ro(&env.db())
        .prepare(query)
        .unwrap()
        .query_map([], |r| Ok(format!("{r:?}")))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Every row of every table, by table.
fn dump(env: &Env) -> BTreeMap<String, Vec<String>> {
    let names: Vec<String> = ro(&env.db())
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let rows = |t: &String| texts(env, &format!("SELECT rowid, * FROM {t} ORDER BY rowid"));
    names.iter().map(|t| (t.clone(), rows(t))).collect()
}

fn schema(env: &Env) -> Vec<String> {
    let q = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name";
    texts(env, q)
}

fn number(env: &Env, query: &str) -> i64 {
    ro(&env.db()).query_row(query, (), |r| r.get(0)).unwrap()
}

fn version(env: &Env) -> i64 {
    number(env, "PRAGMA user_version")
}

/// A populated v8 store (this build's without what v9 adds) and the
/// checkpoints of its active session: three with one list, each in full.
fn v8_store() -> (Env, Vec<Checkpoint>) {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"kept").unwrap();
    let renamed = OverlayEntry {
        path: rp("new.rs"),
        kind: EntryKind::Renamed {
            from: rp("old.rs"),
            blob: blob.clone(),
        },
        mode: 0o100755,
    };
    let list = vec![added("a.rs", &blob), deleted("gone.rs"), renamed];
    let recorded = ["1", "2", "3"].map(|call| {
        let cp = tool_cp(call, list.clone());
        let id = s.record_checkpoint(cp.clone()).unwrap();
        Checkpoint { id, ..cp }
    });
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
        .execute_batch(&format!("PRAGMA foreign_keys = 1; {TO_V8}"))
        .unwrap();
    (env, recorded.into())
}

#[test]
fn v8_to_v9_keeps_every_row_and_ends_at_the_fresh_schema() {
    let (env, _) = v8_store();
    let before = dump(&env);
    assert_eq!(before["overlay_entries"].len(), 9, "three lists in full");
    env.open().close().unwrap();
    assert_eq!(version(&env), 9);

    let mut after = dump(&env);
    for table in NEW_TABLES {
        assert!(!before.contains_key(table), "{table}");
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
    assert_eq!(kept, 8);
}

#[test]
fn v8_to_v9_keeps_every_list_and_new_checkpoints_share_them() {
    let (env, want) = v8_store();
    let before = dump(&env)["overlay_entries"].clone();
    let reads_all = |s: &Store| {
        for cp in &want {
            assert_eq!(&s.checkpoint(&sid(), cp.id).unwrap(), cp);
        }
        s.quick_check().unwrap();
    };
    // A new CLI beside an old daemon reads the v8 store as it is.
    let old = Store::open_read_only(&env.root).unwrap();
    reads_all(&old);
    assert_eq!(version(&env), 8);

    let s = env.open();
    let refs = "SELECT count(*) FROM checkpoint_overlay_refs";
    assert_eq!(number(&env, refs), 0, "nothing is shared after the fact");
    reads_all(&s);

    // The next equal list shares the one of the newest checkpoint.
    let list = want[2].entries.clone();
    let next = s.record_checkpoint(tool_cp("4", list.clone())).unwrap();
    assert_eq!(s.checkpoint(&sid(), next).unwrap().entries, list);
    assert_eq!(dump(&env)["overlay_entries"], before, "no copy of the list");
    let source = "SELECT source FROM checkpoint_overlay_refs WHERE checkpoint = 4";
    assert_eq!(number(&env, source), 3);
    s.quick_check().unwrap();
    // The CLI that opened the store before the migration sees it too.
    assert_eq!(old.checkpoint(&sid(), next).unwrap().entries, list);
    old.close().unwrap();
    s.close().unwrap();
}

/// The CLI may read a store its daemon has not migrated yet.
#[test]
fn a_v8_store_reads_as_one_without_snapshots() {
    let (env, _) = v8_store();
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
    let (env, _) = v8_store();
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
