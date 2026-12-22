//! The v9 migration adds only `checkpoint_overlay_refs`: the lists a v8
//! store holds stay where they are, each in full (store.md §4.4d).

mod support;

use std::fs;

use strata_store::Store;
use strata_types::{Checkpoint, EntryKind, OverlayEntry};
use support::world::*;
use support::*;

/// What a v8 store holds instead of references: every list in full.
const TO_V8: &str = "\
INSERT INTO overlay_entries (session, checkpoint, path, kind, blob, from_path, mode) \
  SELECT r.session, r.checkpoint, e.path, e.kind, e.blob, e.from_path, e.mode \
  FROM checkpoint_overlay_refs r \
  JOIN overlay_entries e ON e.session = r.session AND e.checkpoint = r.source; \
DROP TRIGGER overlay_entries_shared_no_delete; \
DROP TABLE checkpoint_overlay_refs; \
PRAGMA user_version = 8;";

fn dump(c: &Connection, query: &str) -> Vec<String> {
    let mut q = c.prepare(query).unwrap();
    let columns = q.column_count().unwrap();
    q.query_map([], |r| {
        (0..columns)
            .map(|i| r.get::<_, Value>(i).map(|v| format!("{v:?}")))
            .collect::<Result<Vec<_>, _>>()
            .map(|v| v.join("|"))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn rows(env: &Env) -> [Vec<String>; 3] {
    let c = ro(&env.db());
    ["checkpoints", "overlay_entries", "blobs"]
        .map(|table| dump(&c, &format!("SELECT * FROM {table} ORDER BY rowid")))
}

fn schema(env: &Env) -> Vec<String> {
    let q = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name";
    dump(&ro(&env.db()), q)
}

fn number(env: &Env, query: &str) -> i64 {
    ro(&env.db()).query_row(query, (), |r| r.get(0)).unwrap()
}

#[test]
fn v8_to_v9_keeps_every_list_and_new_checkpoints_share_them() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let blob = s.put_bytes(b"checkpoint content").unwrap();
    let renamed = OverlayEntry {
        path: rp("new.rs"),
        kind: EntryKind::Renamed {
            from: rp("old.rs"),
            blob: blob.clone(),
        },
        mode: 0o100755,
    };
    let list = vec![added("a.rs", &blob), deleted("gone.rs"), renamed];
    let mut want: Vec<Checkpoint> = Vec::new();
    for call in ["1", "2", "3"] {
        let cp = tool_cp(call, list.clone());
        let id = s.record_checkpoint(cp.clone()).unwrap();
        want.push(Checkpoint { id, ..cp });
    }
    s.close().unwrap();
    bare(&env.db()).execute_batch(TO_V8).unwrap();
    let before = rows(&env);
    assert_eq!(before[1].len(), 9, "three lists in full");

    let reads_all = |s: &Store| {
        for cp in &want {
            assert_eq!(&s.checkpoint(&sid(), cp.id).unwrap(), cp);
        }
        s.quick_check().unwrap();
    };
    // A new CLI beside an old daemon reads the v8 store as it is.
    let old = Store::open_read_only(&env.root).unwrap();
    reads_all(&old);
    assert_eq!(number(&env, "PRAGMA user_version"), 8);

    let s = env.open();
    assert_eq!(number(&env, "PRAGMA user_version"), 9);
    assert_eq!(rows(&env), before, "no row is rewritten");
    let refs = "SELECT count(*) FROM checkpoint_overlay_refs";
    assert_eq!(number(&env, refs), 0, "nothing is shared after the fact");
    reads_all(&s);

    // The next equal list shares the one of the newest checkpoint.
    let next = s.record_checkpoint(tool_cp("4", list.clone())).unwrap();
    assert_eq!(s.checkpoint(&sid(), next).unwrap().entries, list);
    assert_eq!(rows(&env)[1], before[1], "no copy of the list");
    let source = "SELECT source FROM checkpoint_overlay_refs WHERE checkpoint = 4";
    assert_eq!(number(&env, source), 3);
    s.quick_check().unwrap();
    // The CLI that opened the store before the migration sees it too.
    assert_eq!(old.checkpoint(&sid(), next).unwrap().entries, list);
    old.close().unwrap();
    s.close().unwrap();

    let fresh = support::env();
    fresh.open().close().unwrap();
    assert_eq!(schema(&env), schema(&fresh));
    let backups: Vec<_> = fs::read_dir(env.store_dir().join("backups"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1);
    let version = bare(&backups[0]).query_row("PRAGMA user_version", (), |r| r.get::<_, i64>(0));
    assert_eq!(version.unwrap(), 8);
}
