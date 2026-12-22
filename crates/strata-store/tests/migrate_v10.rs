//! The v10 migration adds the publish plan tables and changes nothing else.
mod support;

use strata_store::Store;
use strata_types::{Batch, ReleaseGroup};
use support::plan::{app_repo, plan, plan_id};
use support::schema::{dump, schema, version};
use support::snap::{K0, checkpoint, name, ready, session, session_id};
use support::world::*;
use support::*;

/// A v9 store with a session, a snapshot of it and an open publish: this
/// build's store without the v10 addition, which leaves the exact v9 schema
/// while v10 is the newest.
fn v9_store() -> Env {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"kept");
    ready(&s, "aaaaaaaa", &seen, cp);
    let group = ReleaseGroup {
        id: 0,
        batches: vec![Batch {
            session: seen.manifest.id.clone(),
            repo: name("app"),
            checkpoint: cp,
            paths: vec![rp("f")],
        }],
    };
    s.record_publish(&group, t(60)).unwrap();
    s.close().unwrap();
    let c = bare(&env.db());
    c.execute_batch(DROP_V10).unwrap();
    c.execute_batch("PRAGMA user_version = 9;").unwrap();
    env
}

#[test]
fn v9_to_v10_keeps_every_row_and_ends_at_the_fresh_schema() {
    let env = v9_store();
    let before = dump(&env);
    assert!(!before["publishes"].is_empty() && !before["snapshots"].is_empty());
    for table in PLAN_TABLES {
        assert!(!before.contains_key(table), "{table}");
    }
    env.open().close().unwrap();
    assert_eq!(version(&env), 10);

    let mut after = dump(&env);
    for table in PLAN_TABLES {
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
fn a_v9_store_reads_as_one_without_plans() {
    let env = v9_store();
    let ro = Store::open_read_only(&env.root).unwrap();
    assert!(ro.publish_plan(&plan_id("aaaaaaaa")).unwrap().is_none());
    assert!(ro.live_plans(t(0)).unwrap().is_empty());
    assert!(ro.plan_results(&plan_id("aaaaaaaa")).unwrap().is_empty());
    assert!(ro.open_plan_results(&name("app")).unwrap().is_empty());
    assert_eq!(ro.gc_preview(K0, &[]).unwrap().plans, 0);
    drop(ro);
    assert_eq!(version(&env), 9);
}

#[test]
fn a_migrated_store_takes_plans_of_its_old_sessions() {
    let env = v9_store();
    let s = env.open();
    let seen = s.session(&session_id("aaaaaaaa")).unwrap().unwrap();
    let made = plan("aaaaaaaa", vec![app_repo(&s, &seen)]);
    s.record_plan(&made).unwrap();
    assert_eq!(s.publish_plan(&made.id).unwrap(), Some(made));
}
