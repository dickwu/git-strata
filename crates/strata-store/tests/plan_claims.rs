//! store.md "Schema v10", claims: a repo of a plan has one run at a time, and
//! a delivered commit that nothing changes any more.
mod support;

use std::collections::BTreeMap;

use serde_json::json;
use strata_store::*;
use strata_types::{Code, PlanRepoResult, PlanStep, PlanSteps, PublishPlan};
use support::plan::{app_repo, plan, plan_id};
use support::snap::{K0, name, oid, session};
use support::world::t;
use support::*;

/// A store with a plan of `app`.
fn planned(env: &Env) -> (Store, PublishPlan) {
    let s = env.open();
    let seen = session(env, &s, "aaaaaaaa");
    let made = plan("aaaaaaaa", vec![app_repo(&s, &seen)]);
    s.record_plan(&made).unwrap();
    (s, made)
}

fn claim(s: &Store, plan: &PublishPlan, at: u64) -> Result<u64> {
    let group = plan.repos[0].group();
    s.claim_plan_repo(&plan.id, &group, Some("ship it"), true, t(at))
}

/// The one claim of `plan`.
fn held(s: &Store, plan: &PublishPlan) -> PlanRepoResult {
    let mut all = s.plan_results(&plan.id).unwrap();
    assert_eq!(all.len(), 1);
    all.remove(0)
}

/// Move the claim on, as a run does.
fn go(s: &Store, plan: &PublishPlan, next: impl Fn(PlanRepoResult) -> PlanRepoResult) {
    let was = held(s, plan);
    let next = next(was.clone());
    assert!(s.replace_plan_result(&was, &next).unwrap());
    assert_eq!(held(s, plan), next);
}

fn committed(r: PlanRepoResult) -> PlanRepoResult {
    PlanRepoResult {
        steps: PlanSteps {
            commit: PlanStep::Done,
            chain: PlanStep::Running,
            ..r.steps
        },
        commit: Some(oid('7')),
        replaced: Some(oid('1')),
        ..r
    }
}

fn with_chain(r: PlanRepoResult, chain: PlanStep) -> PlanRepoResult {
    let steps = PlanSteps { chain, ..r.steps };
    PlanRepoResult { steps, ..r }
}

fn with_push(r: PlanRepoResult, push: PlanStep) -> PlanRepoResult {
    let steps = PlanSteps { push, ..r.steps };
    PlanRepoResult { steps, ..r }
}

fn close(s: &Store, publish: u64, commit: Option<char>) {
    let outcome = json!({ "repo": "app", "commit": commit.map(oid) });
    let (from, to) = (PublishPhase::Running, PublishPhase::Done);
    let closed = s.set_publish_phase(publish, from, to, Some(&outcome), t(130));
    assert!(closed.unwrap());
}

#[test]
fn a_claim_and_its_publish_are_one_record_that_survives_a_restart() {
    let env = env();
    let (s, made) = planned(&env);
    assert_eq!(s.plan_results(&made.id).unwrap(), []);
    let publish = claim(&s, &made, 120).unwrap();
    s.close().unwrap();
    let s = env.open();
    let steps = PlanSteps {
        commit: PlanStep::Running,
        chain: PlanStep::NotStarted,
        push: PlanStep::NotStarted,
        rebase: PlanStep::NotStarted,
        auto_close: PlanStep::NotStarted,
    };
    let want = PlanRepoResult {
        plan: made.id.clone(),
        repo: name("app"),
        publish,
        attempts: 1,
        steps,
        commit: None,
        replaced: None,
        push_message: None,
        claimed: t(120),
        updated: t(120),
    };
    assert_eq!(held(&s, &made), want);
    let row = s.publish_record(publish).unwrap().unwrap();
    assert_eq!(row.phase, PublishPhase::Running);
    assert_eq!(row.group.batches, made.repos[0].group().batches);
    assert_eq!(row.message.as_deref(), Some("ship it"));
    // A publish plans the rebase of its sessions, whatever asked for it.
    let waits = s.rebase_pending(None).unwrap();
    assert_eq!(waits[0].planned_publish, Some(publish));
}

#[test]
fn a_repo_that_does_not_push_is_claimed_without_one() {
    let env = env();
    let (s, made) = planned(&env);
    let group = made.repos[0].group();
    s.claim_plan_repo(&made.id, &group, None, false, t(120))
        .unwrap();
    assert_eq!(held(&s, &made).steps.push, PlanStep::NotRequested);
}

#[test]
fn a_repo_has_one_run_at_a_time_and_one_commit() {
    let env = env();
    let (s, made) = planned(&env);
    let refused = |s: &Store, by: u64| {
        let before = s.publishes().unwrap();
        let e = claim(s, &made, 125).unwrap_err();
        assert_reason(&e, Code::Busy, "plan_claimed");
        assert_eq!(detail(&e, "publish"), Some(&json!(by)));
        assert_eq!(s.publishes().unwrap(), before, "no row either");
    };
    let first = claim(&s, &made, 120).unwrap();
    refused(&s, first);

    // It ended before anything reached the chain: the repo is free again.
    close(&s, first, None);
    let second = claim(&s, &made, 140).unwrap();
    assert!(second > first);
    let now = held(&s, &made);
    assert_eq!(
        (now.publish, now.attempts, now.claimed),
        (second, 2, t(140))
    );
    refused(&s, second);

    // The chain may have the commit, or has it: nobody starts it again.
    go(&s, &made, committed);
    close(&s, second, Some('7'));
    refused(&s, second);
    go(&s, &made, |r| with_chain(r, PlanStep::Done));
    refused(&s, second);
}

#[test]
fn a_claim_names_a_plan_that_exists_and_one_repo_of_it() {
    let env = env();
    let (s, made) = planned(&env);
    let group = made.repos[0].group();
    let claim = |id: &str, group| s.claim_plan_repo(&plan_id(id), group, None, true, t(120));
    assert!(claim("zzzzzzzz", &group).is_err());

    let mut mixed = group.clone();
    let other = strata_types::Batch {
        repo: name("lib"),
        ..mixed.batches[0].clone()
    };
    mixed.batches.push(other);
    let e = claim("aaaaaaaa", &mixed).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "repos");
    assert_eq!(s.publishes().unwrap(), [], "all of it or nothing");
    assert_eq!(s.plan_results(&made.id).unwrap(), []);
}

#[test]
fn a_step_is_written_over_what_was_read_or_not_at_all() {
    let env = env();
    let (s, made) = planned(&env);
    claim(&s, &made, 120).unwrap();
    let old = held(&s, &made);
    go(&s, &made, committed);
    let now = held(&s, &made);
    let late = PlanRepoResult {
        updated: t(150),
        ..old.clone()
    };
    assert!(!s.replace_plan_result(&old, &late).unwrap());
    assert_eq!(held(&s, &made), now);

    let other_run = PlanRepoResult {
        publish: now.publish + 1,
        ..now.clone()
    };
    let e = s.replace_plan_result(&now, &other_run).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "claim");
}

#[test]
fn what_becomes_of_the_push_leaves_the_commit_alone() {
    let env = env();
    let (s, made) = planned(&env);
    claim(&s, &made, 120).unwrap();
    go(&s, &made, committed);
    go(&s, &made, |r| with_chain(r, PlanStep::Done));
    go(&s, &made, |r| with_push(r, PlanStep::Running));
    go(&s, &made, |r| PlanRepoResult {
        push_message: Some("denied by policy".into()),
        ..with_push(r, PlanStep::Rejected)
    });
    let rejected = held(&s, &made);
    assert_eq!(rejected.commit, Some(oid('7')));
    assert_eq!(rejected.steps.chain, PlanStep::Done);

    for wrong in [
        PlanRepoResult {
            commit: Some(oid('8')),
            ..rejected.clone()
        },
        with_chain(rejected.clone(), PlanStep::Unknown),
    ] {
        assert!(s.replace_plan_result(&rejected, &wrong).is_err());
        assert_eq!(held(&s, &made), rejected);
    }

    // A later push may land it; from then on it has landed.
    go(&s, &made, |r| PlanRepoResult {
        push_message: None,
        ..with_push(r, PlanStep::Done)
    });
    let landed = held(&s, &made);
    let lost = with_push(landed.clone(), PlanStep::Unknown);
    assert!(s.replace_plan_result(&landed, &lost).is_err());
}

#[test]
fn a_push_with_an_answer_or_without_one_is_not_begun_again() {
    let env = env();
    let (s, made) = planned(&env);
    claim(&s, &made, 120).unwrap();
    go(&s, &made, committed);
    go(&s, &made, |r| with_chain(r, PlanStep::Done));
    let refused = |to: &[PlanStep]| {
        let was = held(&s, &made);
        for push in to {
            let next = with_push(was.clone(), *push);
            let written = s.replace_plan_result(&was, &next);
            assert!(written.is_err(), "{:?} to {push:?}", was.steps.push);
        }
        assert_eq!(held(&s, &made), was);
    };
    use PlanStep::{NotRequested, NotStarted, Rejected, Running, Unknown};
    go(&s, &made, |r| with_push(r, Running));
    go(&s, &made, |r| with_push(r, Unknown));
    refused(&[NotRequested, NotStarted, Running]);
    // The ref audit may still tell that the remote refused it.
    go(&s, &made, |r| with_push(r, Rejected));
    refused(&[NotRequested, NotStarted, Running, Unknown]);
}

#[test]
fn what_an_open_ref_update_wrote_down_stays() {
    let env = env();
    let (s, made) = planned(&env);
    claim(&s, &made, 120).unwrap();
    go(&s, &made, committed);
    for chain in [PlanStep::Running, PlanStep::Unknown] {
        go(&s, &made, |r| with_chain(r, chain));
        let was = held(&s, &made);
        let commit = PlanRepoResult {
            commit: Some(oid('8')),
            ..was.clone()
        };
        let replaced = PlanRepoResult {
            replaced: None,
            ..was.clone()
        };
        for wrong in [commit, replaced] {
            assert!(s.replace_plan_result(&was, &wrong).is_err(), "{chain:?}");
        }
        assert_eq!(held(&s, &made), was);
    }
    let was = held(&s, &made);
    let again = with_chain(was.clone(), PlanStep::Running);
    assert!(s.replace_plan_result(&was, &again).is_err());
}

#[test]
fn no_statement_moves_a_delivered_claim_back_or_deletes_an_open_one() {
    let env = env();
    let (s, made) = planned(&env);
    let publish = claim(&s, &made, 120).unwrap();
    go(&s, &made, committed);
    go(&s, &made, |r| with_chain(r, PlanStep::Done));
    let before = held(&s, &made);
    let try_all = |gc: bool, cases: &[(&str, &str)]| {
        let (c, _gate) = raw(&env.db(), gc);
        for (q, why) in cases {
            let e = c.execute(q, ()).unwrap_err().to_string();
            assert!(e.contains(why), "{q}: {e}");
        }
    };
    let (update, delete) = (
        "illegal update: publish_plan_claims",
        "illegal delete: publish_plan_claims",
    );
    try_all(
        false,
        &[
            (
                "UPDATE publish_plan_claims SET commit_oid = replaced",
                update,
            ),
            (
                "UPDATE publish_plan_claims SET ref_state = 'running'",
                update,
            ),
            (
                "UPDATE publish_plan_claims SET publish = publish + 1",
                update,
            ),
            ("UPDATE publish_plan_claims SET repo = 'lib'", update),
            ("DELETE FROM publish_plan_claims", delete),
        ],
    );
    assert_eq!(held(&s, &made), before);

    // A push that may have been sent is not one that was never begun.
    go(&s, &made, |r| with_push(r, PlanStep::Unknown));
    let before = held(&s, &made);
    let unsent = "UPDATE publish_plan_claims SET push_state = 'not_started'";
    try_all(
        true,
        &[
            (unsent, update),
            ("DELETE FROM publish_plan_claims", delete),
        ],
    );
    assert_eq!(held(&s, &made), before);

    // A second claim cannot be written around the store either.
    let again = "INSERT INTO publish_plan_claims SELECT * FROM publish_plan_claims";
    let (c, _gate) = raw(&env.db(), false);
    assert!(c.execute(again, ()).is_err());
    assert_eq!(held(&s, &made).publish, publish);
}

#[test]
fn a_claim_passes_on_only_to_a_publish_that_starts() {
    let env = env();
    let (s, made) = planned(&env);
    let first = claim(&s, &made, 120).unwrap();
    close(&s, first, None);
    // Another publish of the same repo, which is over.
    let group = made.repos[0].group();
    let other = s.record_publish(&group, t(140)).unwrap();
    let mut next = "UPDATE publish_plan_claims SET publish = ".to_owned();
    next.push_str(&other.to_string());
    let (c, _gate) = raw(&env.db(), false);
    let refused = |q: &str| {
        let e = c.execute(q, ()).unwrap_err().to_string();
        assert!(
            e.contains("illegal update: publish_plan_claims"),
            "{q}: {e}"
        );
    };
    // It starts with nothing on the chain.
    let commit = "7".repeat(40);
    refused(&format!(
        "{next}, commit_state = 'done', commit_oid = '{commit}', ref_state = 'running'"
    ));
    close(&s, other, None);
    refused(&next);
    assert_eq!(held(&s, &made).publish, first);
}

#[test]
fn open_claims_are_the_ones_a_look_at_git_can_move() {
    let env = env();
    let (s, made) = planned(&env);
    let open = || s.open_plan_results(&name("app")).unwrap().len();
    let publish = claim(&s, &made, 120).unwrap();
    assert_eq!(open(), 1, "running");
    assert_eq!(s.open_plan_results(&name("lib")).unwrap(), []);
    go(&s, &made, committed);
    go(&s, &made, |r| with_chain(r, PlanStep::Done));
    assert_eq!(open(), 1, "committed, not pushed");
    go(&s, &made, |r| with_push(r, PlanStep::Rejected));
    assert_eq!(open(), 1, "a rejected push can be made up for");
    go(&s, &made, |r| with_push(r, PlanStep::Done));
    assert_eq!(open(), 0);

    // Pushed, but its row was left open by a run that died.
    let (from, to) = (PublishPhase::Running, PublishPhase::Unknown);
    assert!(
        s.set_publish_phase(publish, from, to, None, t(130))
            .unwrap()
    );
    assert_eq!(open(), 1);
}

#[test]
fn a_plan_outlives_its_expiry_while_a_claim_is_unsettled() {
    let env = env();
    let (s, made) = planned(&env);
    let live = |at| s.live_plans(t(at)).unwrap();
    let publish = claim(&s, &made, 120).unwrap();
    close(&s, publish, None);
    go(&s, &made, |r| PlanRepoResult {
        steps: PlanSteps {
            commit: PlanStep::NotStarted,
            ..r.steps
        },
        ..r
    });
    assert_eq!(live(150), std::slice::from_ref(&made));
    assert_eq!(live(200), [], "nothing is open, and no run may start");
    claim(&s, &made, 150).unwrap();
    go(&s, &made, committed);
    go(&s, &made, |r| with_chain(r, PlanStep::Unknown));
    assert_eq!(live(200), std::slice::from_ref(&made));
}

#[test]
fn gc_keeps_a_plan_whose_outcome_nobody_knows() {
    let env = env();
    let (s, made) = planned(&env);
    claim(&s, &made, 120).unwrap();
    go(&s, &made, committed);
    go(&s, &made, |r| with_chain(r, PlanStep::Done));
    go(&s, &made, |r| with_push(r, PlanStep::Unknown));
    assert_eq!(s.gc_preview(K0, &[]).unwrap().plans, 0);
    assert_eq!(s.gc(K0).unwrap().plans, 0);
    assert_eq!(held(&s, &made).commit, Some(oid('7')));

    go(&s, &made, |r| with_push(r, PlanStep::Done));
    assert_eq!(s.gc_preview(K0, &[]).unwrap().plans, 1);
    assert_eq!(s.gc(K0).unwrap().plans, 1);
    assert_eq!(s.publish_plan(&made.id).unwrap(), None);
    assert_eq!(s.plan_results(&made.id).unwrap(), []);
    assert_eq!(s.publishes().unwrap().len(), 1, "the publish stays");
}

/// The engine looks for the children of a deleted row in an index on exactly
/// the columns of the foreign key. Without one it reads the whole table, once
/// for every row that gc deletes.
#[test]
fn every_foreign_key_of_the_plan_tables_has_an_index_on_its_columns() {
    let env = env();
    env.open().close().unwrap();
    let c = bare(&env.db());
    // The first column of each row, and the name in column `at`.
    let names = |pragma: String, at: usize| -> Vec<(i64, String)> {
        let mut q = c.prepare(&pragma).unwrap();
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(at)?))).unwrap();
        rows.map(|row| row.unwrap()).collect()
    };
    let mut seen = 0;
    for table in PLAN_TABLES {
        let mut keys: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        for (key, column) in names(format!("PRAGMA foreign_key_list({table})"), 3) {
            keys.entry(key).or_default().push(column);
        }
        let indexes: Vec<Vec<String>> = names(format!("PRAGMA index_list({table})"), 1)
            .into_iter()
            .map(|(_, index)| names(format!("PRAGMA index_info({index})"), 2))
            .map(|columns| columns.into_iter().map(|(_, name)| name).collect())
            .collect();
        for key in keys.values() {
            assert!(indexes.contains(key), "{table} {key:?}: {indexes:?}");
        }
        seen += keys.len();
    }
    assert_eq!(seen, 3);
}
