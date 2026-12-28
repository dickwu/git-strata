//! store.md "Schema v10": a publish plan is written once, read back as it was
//! made, and goes with the retention window after it expired.
mod support;

use serde_json::json;
use strata_store::*;
use strata_types::{CheckpointId, Code, PublishPlan};
use support::plan::{app_repo, plan, plan_id, tree};
use support::snap::{K0, name, remove, session, session_id};
use support::world::t;
use support::*;

fn stored(env: &Env) -> (Store, PublishPlan) {
    let s = env.open();
    let seen = session(env, &s, "aaaaaaaa");
    let app = app_repo(&s, &seen);
    let lib = strata_types::PlanRepo {
        repo: name("aux"),
        tree: tree('9'),
        batches: vec![],
        ..app.clone()
    };
    // Its order is the caller's, not the alphabet's.
    let made = plan("aaaaaaaa", vec![app, lib]);
    s.record_plan(&made).unwrap();
    (s, made)
}

#[test]
fn a_plan_reads_back_as_it_was_made_after_a_restart() {
    let env = env();
    let (s, made) = stored(&env);
    assert_eq!(s.publish_plan(&made.id).unwrap().as_ref(), Some(&made));
    s.close().unwrap();
    let s = env.open();
    let found = s.publish_plan(&made.id).unwrap().unwrap();
    assert_eq!(found, made);
    let order: Vec<&str> = found.repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(order, ["app", "aux"]);
    assert_eq!(s.publish_plan(&plan_id("zzzzzzzz")).unwrap(), None);
}

#[test]
fn a_group_plan_keeps_the_checked_dependencies_and_counts() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let mut app = app_repo(&s, &seen);
    app.validation = Some(strata_types::PlanValidation {
        deps: app.batches[0].base.deps.clone(),
        inputs_hash: "f".repeat(64),
        checks_ran: 1,
        group_checks_ran: 2,
    });
    let made = plan("aaaaaaaa", vec![app]);
    s.record_plan(&made).unwrap();
    s.close().unwrap();
    assert_eq!(env.open().publish_plan(&made.id).unwrap(), Some(made));
}

#[test]
fn live_plans_end_at_their_expiry() {
    let env = env();
    let (s, made) = stored(&env);
    assert_eq!(s.live_plans(t(199)).unwrap(), std::slice::from_ref(&made));
    assert_eq!(s.live_plans(t(200)).unwrap(), []);
    assert!(
        s.publish_plan(&made.id).unwrap().is_some(),
        "still readable"
    );
}

#[test]
fn a_plan_needs_repos_a_lifetime_and_checkpoints_that_exist() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let app = app_repo(&s, &seen);
    let good = plan("aaaaaaaa", vec![app.clone()]);

    let empty = PublishPlan {
        repos: vec![],
        ..good.clone()
    };
    let e = s.record_plan(&empty).unwrap_err();
    assert_eq!(detail(&e, "field"), Some(&json!("repos")));

    let over = PublishPlan {
        expires: good.created,
        ..good.clone()
    };
    let e = s.record_plan(&over).unwrap_err();
    assert_eq!(detail(&e, "field"), Some(&json!("expires")));

    let mut lost = app.clone();
    lost.batches[0].checkpoint = CheckpointId::try_from(99u64).unwrap();
    let e = s
        .record_plan(&plan("bbbbbbbb", vec![app, lost]))
        .unwrap_err();
    assert_code(&e, Code::NoSuchCheckpoint);
    assert_eq!(s.live_plans(t(0)).unwrap(), [], "all of a plan or nothing");

    let other = strata_types::PlanRepo {
        repo: name("aux"),
        ..good.repos[0].clone()
    };
    let e = s.record_plan(&plan("cccccccc", vec![other])).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "checkpoint_repo");
    assert_eq!(detail(&e, "checkpoint_repo"), Some(&json!("app")));

    remove(&s, &session_id("aaaaaaaa"));
    assert_code(&s.record_plan(&good).unwrap_err(), Code::NoSuchSession);
}

#[test]
fn no_statement_changes_a_plan_or_deletes_it_outside_gc() {
    let env = env();
    let (s, made) = stored(&env);
    let (c, _) = raw(&env.db(), false);
    for (q, why) in [
        (
            "UPDATE publish_plans SET expires_ns = expires_ns + 1",
            "immutable: publish_plans",
        ),
        (
            "UPDATE publish_plan_repos SET tree = base",
            "immutable: publish_plan_repos",
        ),
        (
            "DELETE FROM publish_plan_repos",
            "delete outside gc: publish_plan_repos",
        ),
        (
            "DELETE FROM publish_plans",
            "delete outside gc: publish_plans",
        ),
    ] {
        let e = c.execute(q, ()).unwrap_err().to_string();
        assert!(e.contains(why), "{q}: {e}");
    }
    let same = "INSERT INTO publish_plan_repos (plan, seq, repo, branch, base, base_tree, tree, detail) \
                SELECT plan, 7, 'web', branch, base, base_tree, base_tree, detail FROM publish_plan_repos WHERE seq = 0";
    assert!(
        c.execute(same, ()).is_err(),
        "a candidate differs from its base"
    );
    drop(c);
    assert_eq!(s.publish_plan(&made.id).unwrap(), Some(made));
}

#[test]
fn gc_takes_a_plan_only_past_the_retention_window() {
    let env = env();
    let (s, made) = stored(&env);
    let forever = std::time::Duration::from_secs(u64::from(u32::MAX));
    assert_eq!(s.gc_preview(forever, &[]).unwrap().plans, 0);
    assert_eq!(s.gc(forever).unwrap().plans, 0);
    assert!(s.publish_plan(&made.id).unwrap().is_some());

    assert_eq!(s.gc_preview(K0, &[]).unwrap().plans, 1);
    assert_eq!(s.gc(K0).unwrap().plans, 1);
    assert_eq!(s.publish_plan(&made.id).unwrap(), None);
    assert!(s.session(&session_id("aaaaaaaa")).unwrap().is_some());
}

#[test]
fn a_missing_plan_is_named() {
    let e = no_such_plan(&plan_id("aaaaaaaa"));
    assert_reason(&e, Code::InvalidInput, "no_such_plan");
    assert_eq!(detail(&e, "plan"), Some(&json!("plan-aaaaaaaa")));
}
