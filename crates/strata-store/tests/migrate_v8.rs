//! The v8 migration adds the index of archived sessions and nothing else.
mod support;

use std::collections::BTreeMap;
use std::path::Path;

use strata_store::{PublishPhase, Store};
use strata_types::{MarkByKind, MarkState, SessionId};
use support::world::*;
use support::*;

/// Of v8 and v9.
const NEW_TABLES: [&str; 6] = [
    "archive_shards",
    "archived_sessions",
    "checkpoint_overlay_refs",
    "snapshots",
    "snapshot_repos",
    "snapshot_pins",
];

fn version(db: &Path) -> Value {
    val(&bare(db), "PRAGMA user_version")
}

fn texts(c: &Connection, q: &str) -> Vec<String> {
    c.prepare(q)
        .unwrap()
        .query_map([], |r| Ok(format!("{r:?}")))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Every row of every table.
fn dump(db: &Path) -> BTreeMap<String, Vec<String>> {
    let c = bare(db);
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let rows = |t: &String| texts(&c, &format!("SELECT rowid, * FROM {t} ORDER BY rowid"));
    names.iter().map(|t| (t.clone(), rows(t))).collect()
}

fn schema(db: &Path) -> Vec<String> {
    let q = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name";
    texts(&bare(db), q)
}

/// A populated v7 store: a current one without what was added since.
fn v7_store(env: &Env) -> SessionId {
    let s = env.open();
    world(env, &s);
    let blob = s.put_bytes(b"content").unwrap();
    let gone = make_session(env, &s, "s-goneaaaa", Some("GWD-7"), t(20));
    let cp = record_cp(&s, &gone, "call", &blob, t(21));
    record_pub(&s, &gone, cp, PublishPhase::Done, t(22));
    remove_session(&s, &gone, t(23));
    let (done, by) = (MarkState::Done, MarkByKind::Agent);
    s.set_mark(&sid(), done, Some("ready"), by, t(24)).unwrap();
    s.close().unwrap();
    bare(&env.db())
        .execute_batch(&format!("PRAGMA foreign_keys = 1; {}", back_to(7)))
        .unwrap();
    gone
}

#[test]
fn v7_to_v8_keeps_every_row_and_adds_an_empty_index() {
    let env = env();
    let gone = v7_store(&env);
    let before = dump(&env.db());
    assert!(before["sessions"].len() == 2 && !before["publish_items"].is_empty());

    // A new CLI beside an old daemon reads the store as it is.
    let ro = Store::open_read_only(&env.root).unwrap();
    assert!(ro.session(&gone).unwrap().is_some());
    assert!(ro.list_archived_sessions(None, 0).unwrap().is_empty());
    assert_eq!(ro.archive_stats().unwrap().shard_count, 0);
    assert!(!ro.is_archived(&gone).unwrap());
    assert!(ro.get_archived_session(&gone).unwrap().is_none());
    drop(ro);
    assert_eq!(version(&env.db()), Value::Integer(7));

    env.open().close().unwrap();
    assert_eq!(version(&env.db()), Value::Integer(10));
    let mut after = dump(&env.db());
    for t in NEW_TABLES.into_iter().chain(PLAN_TABLES).chain(FORK_TABLES) {
        assert_eq!(after.remove(t), Some(vec![]), "{t}");
    }
    assert_eq!(after, before);
    let c = bare(&env.db());
    assert!(texts(&c, "PRAGMA foreign_key_check").is_empty());
    assert_eq!(val(&c, "PRAGMA integrity_check"), Value::Text("ok".into()));
    drop(c);
    let fresh = support::env();
    fresh.open().close().unwrap();
    assert_eq!(schema(&env.db()), schema(&fresh.db()));

    let backups = listing(&env.store_dir().join("backups"));
    let backups: Vec<_> = backups
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "db"))
        .collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    let backup = env.store_dir().join("backups").join(backups[0]);
    assert_eq!(version(&backup), Value::Integer(7));
    assert_eq!(dump(&backup), before);

    // Opening it again changes nothing.
    env.open().close().unwrap();
    assert_eq!(
        listing(&env.store_dir().join("backups"))
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "db"))
            .count(),
        1
    );
}
