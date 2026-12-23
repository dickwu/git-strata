//! The v10 migration adds the tables of the publish plans and of the forks and
//! merges, and changes nothing else.
mod support;

use strata_store::{FixedBases, ForkState, Lifecycle, ReleaseReason, SnapshotState, Store};
use strata_types::{Batch, ReleaseGroup};
use support::fork::{fork, parent};
use support::plan::{app_repo, plan, plan_id};
use support::schema::{dump, schema, version};
use support::snap::{K0, advance, checkpoint, name, ready, release, session, session_id, snap};
use support::world::*;
use support::*;

/// A v9 store with a ready snapshot, a released one, a removed session and an
/// open publish: this build's store without the v10 additions, which leaves the
/// exact v9 schema while v10 is the newest.
fn v9_store() -> Env {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    let cp = checkpoint(&s, &seen, b"later");
    ready(&s, "bbbbbbbb", &seen, cp);
    release(&s, "bbbbbbbb", ReleaseReason::Dropped, 300);
    let old = session(&env, &s, "bbbbbbbb").manifest.id;
    advance(&s, &old, Lifecycle::Active, Lifecycle::Removing);
    advance(&s, &old, Lifecycle::Removing, Lifecycle::Removed);
    let group = ReleaseGroup {
        id: 0,
        batches: vec![Batch {
            session: seen.manifest.id,
            repo: name("app"),
            checkpoint: cp,
            paths: vec![rp("f")],
        }],
    };
    s.record_publish(&group, t(60)).unwrap();
    s.close().unwrap();
    bare(&env.db()).execute_batch(&back_to(9)).unwrap();
    env
}

#[test]
fn v9_to_v10_keeps_every_row_and_ends_at_the_fresh_schema() {
    let env = v9_store();
    let added = || PLAN_TABLES.into_iter().chain(FORK_TABLES);
    let before = dump(&env);
    assert!(!before["publishes"].is_empty() && before["snapshots"].len() == 2);
    for table in added() {
        assert!(!before.contains_key(table), "{table}");
    }
    env.open().close().unwrap();
    assert_eq!(version(&env), 10);

    let mut after = dump(&env);
    for table in added() {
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
fn a_v9_store_reads_as_one_without_plans_or_forks() {
    let env = v9_store();
    let ro = Store::open_read_only(&env.root).unwrap();
    assert!(ro.publish_plan(&plan_id("aaaaaaaa")).unwrap().is_none());
    assert!(ro.live_plans(t(0)).unwrap().is_empty());
    assert!(ro.plan_results(&plan_id("aaaaaaaa")).unwrap().is_empty());
    assert!(ro.open_plan_results(&name("app")).unwrap().is_empty());

    let parent = session_id("aaaaaaaa");
    assert_eq!(ro.fork_of(&parent).unwrap(), None);
    assert!(ro.forks_of(&parent).unwrap().is_empty());
    assert_eq!(ro.fixed_bases().unwrap(), FixedBases::default());
    assert!(ro.merges_into(&parent).unwrap().is_empty());
    assert!(ro.snapshot_holds(&snap("aaaaaaaa")).unwrap().is_empty());

    let preview = ro.gc_preview(K0, &[]).unwrap();
    assert_eq!(preview.plans, 0);
    assert_eq!(preview.sessions, ["s-bbbbbbbb"]);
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
