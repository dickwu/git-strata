//! The claims of strict plans (publish.md, "Claims"): a step is in the store
//! before git or origin can see it. What a run that died left behind is told
//! from git, the ref audit and the publish row; where none of them proves
//! anything, nobody guesses and nobody tries again.

mod support;
#[path = "support/strict.rs"]
mod world;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_publish::Published;
use strata_publish::seams::{self, FailPoint, PublishFault};
use strata_store::{PublishPhase, PublishRecord, RefOp, RefOutcome};
use strata_types::PlanStep::{self, Done, NotRequested, NotStarted, Rejected, Unknown, Waiting};
use strata_types::{Code, PlanRepoResult, PublishPlan, PushOutcome, ReleaseGroup, StrataError};
use support::*;
use world::{edited, plan, prepare, publish, ran, recover, settle};

const TOOL: &str = "tool";
const CHAIN: &str = "refs/strata/publish/main";
const ANCHOR: &str = "refs/strata/anchor/main";
const TRACKING: &str = "refs/strata/remotes/origin/main";
/// What a recovery answers that closed no publish row.
const NO_ROW: [u64; 0] = [];

fn fx() -> Fx {
    let fx = Fx::with(&[TOOL]);
    fx.git_of(TOOL).fetch("origin", "main").unwrap();
    fx
}

/// A plan of one edited file of `tool`, in the store.
fn planned(fx: &Fx) -> PublishPlan {
    let (_, request) = edited(fx, TOOL, "src/index.ts", b"planned\n");
    let plan = plan(vec![prepare(fx, TOOL, &request).unwrap()], Vec::new());
    world::record(fx, &plan);
    plan
}

fn claim(fx: &Fx, plan: &PublishPlan) -> PlanRepoResult {
    let mut all = fx.store().plan_results(&plan.id).unwrap();
    assert_eq!(all.len(), 1);
    all.remove(0)
}

/// Commit, ref, push and rebase; closing the sessions is the daemon's step.
fn steps(fx: &Fx, plan: &PublishPlan) -> [PlanStep; 4] {
    let steps = claim(fx, plan).steps;
    assert_eq!(steps.auto_close, NotStarted);
    [steps.commit, steps.chain, steps.push, steps.rebase]
}

fn row(fx: &Fx, plan: &PublishPlan) -> PublishRecord {
    let id = claim(fx, plan).publish;
    fx.store().publish_record(id).unwrap().unwrap()
}

fn outcome(fx: &Fx, plan: &PublishPlan) -> Value {
    let row = row(fx, plan);
    assert_eq!(row.phase, PublishPhase::Done);
    row.outcome.unwrap()
}

/// The daemon dies when a run of `plan` gets to `at`.
fn die(fx: &Fx, plan: &PublishPlan, at: FailPoint) {
    seams::crash_once(fx.git_of(TOOL), at);
    let died = catch_unwind(AssertUnwindSafe(|| publish(fx, TOOL, plan, &[])));
    assert!(died.is_err(), "{at:?} was not reached");
    assert_eq!(row(fx, plan).phase, PublishPhase::Running, "{at:?}");
}

/// Another run of `plan` is refused, and nothing is written or sent for it.
fn never_again(fx: &Fx, plan: &PublishPlan, why: &str) {
    ran(fx, TOOL, &[]);
    let e = publish(fx, TOOL, plan, &[]).unwrap_err();
    assert_eq!((e.code, reason(&e)), (Code::Busy, Some(why)), "{e:?}");
    assert_eq!(ran(fx, TOOL, &["commit-tree", "update-ref", "push"]), 0);
}

/// How many commits `rev` is ahead of `from`.
fn ahead(fx: &Fx, from: &str, rev: &str) -> String {
    let range = format!("{from}..{rev}");
    let count = fx.sb.git(&fx.main(TOOL), &["rev-list", "--count", &range]);
    count.trim().to_owned()
}

#[test]
fn a_finished_run_leaves_each_step_and_what_it_belongs_to() {
    let fx = fx();
    let plan = planned(&fx);
    let done = publish(&fx, TOOL, &plan, &[]).unwrap();
    let claim = claim(&fx, &plan);
    assert_eq!((claim.publish, claim.attempts), (done.id, 1));
    assert_eq!(claim.commit.as_ref(), Some(&done.commit));
    assert_eq!(claim.replaced, None, "there was no chain before");
    assert_eq!(steps(&fx, &plan), [Done; 4]);

    // One number for the claim, the row, its items and the ref audit.
    let items = row(&fx, &plan).group.batches;
    assert_eq!(items, plan.repos[0].group().batches);
    let audit = fx.store().ref_changes(done.id).unwrap();
    let told: Vec<_> = audit.iter().map(|c| (c.op, c.outcome)).collect();
    let applied = (RefOp::UpdateRef, RefOutcome::Applied);
    assert_eq!(told, [applied, (RefOp::Push, RefOutcome::Pushed)]);
    assert!(audit.iter().all(|c| c.new == done.commit));
    assert_eq!(fx.store().open_plan_results(&fx.rn(TOOL)).unwrap(), []);
}

#[test]
fn a_repo_that_does_not_push_ends_with_its_commit() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).publish.push = false;
    let plan = planned(&fx);
    publish(&fx, TOOL, &plan, &[]).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, NotRequested, Done]);
}

#[test]
fn a_run_that_died_before_the_chain_moved_left_nothing_and_may_run_again() {
    let mut fx = fx();
    let plan = planned(&fx);
    let origin = fx.origin_head(TOOL, "main");
    die(&fx, &plan, FailPoint::BeforeRefs);
    let open = claim(&fx, &plan);
    assert_eq!(steps(&fx, &plan)[..2], [Done, PlanStep::Running]);
    assert!(open.commit.is_some(), "written down before the ref moves");

    assert_eq!(world::restart(&mut fx, TOOL), [open.publish]);
    assert_eq!(steps(&fx, &plan), [NotStarted; 4]);
    let closed = claim(&fx, &plan);
    assert_eq!(closed.commit, None, "a commit that no ref names is nothing");
    let outcome = outcome(&fx, &plan);
    assert_eq!(outcome["commit"], Value::Null);
    assert_eq!(outcome["stopped"], "Interrupted");
    assert_eq!(outcome["plan"], json!(plan.id));
    assert_eq!(fx.read_ref(TOOL, CHAIN), None);

    let done = publish(&fx, TOOL, &plan, &[]).unwrap();
    let again = claim(&fx, &plan);
    assert_eq!((again.publish, again.attempts), (done.id, 2));
    assert_eq!(steps(&fx, &plan), [Done; 4]);
    assert_eq!(ahead(&fx, &origin, done.commit.as_str()), "1");
}

#[test]
fn a_commit_on_the_chain_is_never_made_or_sent_again() {
    let mut fx = fx();
    let plan = planned(&fx);
    let origin = fx.origin_head(TOOL, "main");
    die(&fx, &plan, FailPoint::AfterRefs);
    let id = claim(&fx, &plan).publish;
    assert!(fx.store().ref_changes(id).unwrap().is_empty());

    assert_eq!(world::restart(&mut fx, TOOL), [id]);
    assert_eq!(steps(&fx, &plan), [Done, Done, NotStarted, Waiting]);
    let commit = claim(&fx, &plan).commit.unwrap();
    assert_eq!(fx.read_ref(TOOL, CHAIN).as_deref(), Some(commit.as_str()));
    let left = outcome(&fx, &plan);
    assert_eq!(left["commit"], json!(commit));
    assert_eq!(left["push"], Value::Null, "no push was sent");
    assert_eq!(left["stopped"], "Interrupted");
    assert_eq!(left["paths"], json!(["src/index.ts"]));

    never_again(&fx, &plan, "plan_claimed");
    assert_eq!(fx.origin_head(TOOL, "main"), origin);
    // Somebody pushes the chain, and the claim is told so.
    world::push_chain(&fx, TOOL, &commit);
    assert_eq!(recover(&fx, TOOL), NO_ROW);
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
}

#[test]
fn a_run_that_died_after_its_push_is_delivered() {
    for (at, rebase) in [
        (FailPoint::AfterPush, Waiting),
        (FailPoint::BeforeRebase, Waiting),
        // All of it was done, and only the row is open.
        (FailPoint::BeforeDone, Done),
    ] {
        let mut fx = fx();
        let plan = planned(&fx);
        die(&fx, &plan, at);
        let id = claim(&fx, &plan).publish;
        assert_eq!(world::restart(&mut fx, TOOL), [id], "{at:?}");
        assert_eq!(steps(&fx, &plan), [Done, Done, Done, rebase], "{at:?}");
        let left = outcome(&fx, &plan);
        assert_eq!(left["push"], json!(PushOutcome::Pushed));
        assert_eq!(left["stopped"], Value::Null);
        never_again(&fx, &plan, "plan_claimed");
    }
}

/// The push of `plan` landed, and the daemon died before it had recorded that.
fn land_unseen(fx: &mut Fx, plan: &PublishPlan) {
    let before = [TRACKING, ANCHOR].map(|r| (r, fx.read_ref(TOOL, r)));
    die(fx, plan, FailPoint::AfterPush);
    for (name, was) in before {
        let main = fx.main(TOOL);
        match was {
            Some(was) => fx.sb.git(&main, &["update-ref", name, &was]),
            None => fx.sb.git(&main, &["update-ref", "-d", name]),
        };
    }
    let commit = claim(fx, plan).commit.unwrap();
    assert_eq!(fx.origin_head(TOOL, "main"), commit.as_str());
    assert_eq!(world::restart(fx, TOOL), NO_ROW);
    assert_eq!(steps(fx, plan), [Done, Done, Unknown, Waiting]);
    assert_eq!(row(fx, plan).phase, PublishPhase::Unknown);
}

#[test]
fn a_push_that_landed_unseen_is_unknown_until_origin_is_asked() {
    let mut fx = fx();
    let plan = planned(&fx);
    land_unseen(&mut fx, &plan);
    ran(&fx, TOOL, &[]);
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(ran(&fx, TOOL, &["push", "commit-tree"]), 0);
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
    assert_eq!(outcome(&fx, &plan)["push"], json!(PushOutcome::Pushed));
}

#[test]
fn origin_is_asked_about_the_branch_that_the_plan_pushed_to() {
    let mut fx = fx();
    let plan = planned(&fx);
    land_unseen(&mut fx, &plan);
    // The repo publishes to another branch by now.
    let release = ["push", "-q", "origin", "main:release"];
    fx.sb.git(&fx.main(TOOL), &release);
    fx.cfg_mut(TOOL).publish.branch = "release".into();
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
}

/// origin's `main` goes on as `trunk`, and so does the repo.
#[test]
fn a_branch_that_origin_renamed_leaves_no_plan_stuck() {
    let mut fx = fx();
    let plan = planned(&fx);
    land_unseen(&mut fx, &plan);
    let origin = fx.sb.root.join("tool-origin.git");
    fx.sb.git(&origin, &["branch", "-m", "main", "trunk"]);
    // That the branch is gone is an answer, and it proves nothing.
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, Unknown, Waiting]);

    // Once the config knows its new name, origin is asked for that one.
    fx.cfg_mut(TOOL).publish.branch = "trunk".into();
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
    assert_eq!(outcome(&fx, &plan)["push"], json!(PushOutcome::Pushed));
}

#[test]
fn an_origin_that_cannot_be_asked_is_an_error_and_no_answer() {
    let mut fx = fx();
    let plan = planned(&fx);
    land_unseen(&mut fx, &plan);
    let origin = fx.sb.root.join("tool-origin.git");
    let away = fx.sb.root.join("away.git");
    std::fs::rename(&origin, &away).unwrap();
    let e = settle(&fx, TOOL, &plan).unwrap_err();
    assert_eq!(detail_str(&e, "remote"), Some("origin"), "{e:?}");
    assert_eq!(steps(&fx, &plan), [Done, Done, Unknown, Waiting]);
    std::fs::rename(&away, &origin).unwrap();
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
}

#[test]
fn what_the_refs_here_prove_needs_no_origin() {
    let fx = fx();
    let plan = planned(&fx);
    die(&fx, &plan, FailPoint::BeforeRefs);
    fx.forget_locks();
    let origin = fx.sb.root.join("tool-origin.git");
    std::fs::rename(&origin, fx.sb.root.join("away.git")).unwrap();
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [NotStarted; 4]);
}

/// A run whose push nobody answered in time, and origin did not take.
fn lost(fx: &Fx, plan: &PublishPlan) -> StrataError {
    let started = Instant::now();
    world::hook(fx, TOOL, "sleep 2\nexit 1");
    seams::set_push_timeout(fx.git_of(TOOL), Some(Duration::from_millis(300)));
    let e = publish(fx, TOOL, plan, &[]).unwrap_err();
    seams::set_push_timeout(fx.git_of(TOOL), None);
    std::thread::sleep(Duration::from_secs(3).saturating_sub(started.elapsed()));
    world::unhook(fx, TOOL);
    e
}

#[test]
fn a_push_nobody_answered_stays_unknown_and_is_not_sent_again() {
    let mut fx = fx();
    let plan = planned(&fx);
    let origin = fx.origin_head(TOOL, "main");
    let e = lost(&fx, &plan);
    assert_eq!((e.code, reason(&e)), (Code::Unknown, Some("push_unknown")));
    let was = claim(&fx, &plan);

    // No question about it makes it a failure, and none sends it.
    let asked = |fx: &Fx| {
        ran(fx, TOOL, &[]);
        settle(fx, TOOL, &plan).unwrap();
        assert_eq!(ran(fx, TOOL, &["push", "commit-tree", "update-ref"]), 0);
    };
    asked(&fx);
    assert_eq!(world::restart(&mut fx, TOOL), NO_ROW);
    assert_eq!(ran(&fx, TOOL, &["push", "commit-tree", "update-ref"]), 0);
    asked(&fx);
    never_again(&fx, &plan, "publish_unknown");
    assert_eq!(steps(&fx, &plan), [Done, Done, Unknown, Waiting]);
    let now = claim(&fx, &plan);
    assert_eq!((now.publish, &now.commit), (was.publish, &was.commit));
    assert_eq!(row(&fx, &plan).phase, PublishPhase::Unknown);
    assert_eq!(fx.origin_head(TOOL, "main"), origin);
    let commit = was.commit.unwrap();
    assert_eq!(fx.read_ref(TOOL, CHAIN).as_deref(), Some(commit.as_str()));

    // Once origin has the commit, the answer is known.
    world::push_chain(&fx, TOOL, &commit);
    assert_eq!(recover(&fx, TOOL), [was.publish]);
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
    assert_eq!(outcome(&fx, &plan)["push"], json!(PushOutcome::Pushed));
}

/// Origin goes on without the commits of the chain, and a human takes them off
/// it: `git-strata chain --accept-origin drop`.
fn drop_chain(fx: &Fx) {
    let files: &[(&str, &[u8])] = &[("README", b"theirs\n")];
    let theirs = fx.land_on_origin(TOOL, "main", files, "theirs");
    for name in [CHAIN, ANCHOR] {
        fx.sb.git(&fx.main(TOOL), &["update-ref", name, &theirs]);
    }
}

#[test]
fn a_commit_that_was_dropped_ends_the_push_nobody_answered() {
    let mut fx = fx();
    let plan = planned(&fx);
    lost(&fx, &plan);
    let was = claim(&fx, &plan);
    drop_chain(&fx);
    // The tracking ref is as old as the last fetch: that it lacks the commit
    // proves nothing.
    assert_eq!(world::restart(&mut fx, TOOL), NO_ROW);
    assert_eq!(steps(&fx, &plan), [Done, Done, Unknown, Waiting]);

    ran(&fx, TOOL, &[]);
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(ran(&fx, TOOL, &["push", "commit-tree", "update-ref"]), 0);
    assert_eq!(steps(&fx, &plan), [Done, Done, Rejected, Waiting]);
    let now = claim(&fx, &plan);
    assert_eq!((now.publish, &now.commit), (was.publish, &was.commit));
    let said = now.push_message.unwrap();
    assert!(
        said.contains("neither origin nor the publish chain"),
        "{said}"
    );
    let left = outcome(&fx, &plan);
    assert_eq!(left["stopped"], "Dropped", "{left:#}");
    assert_eq!(left["commit"], Value::Null, "{left:#}");
    assert_eq!(left["reconciled"]["commit"], json!(was.commit), "{left:#}");
    // The plan keeps its answer. Another one can publish the change.
    never_again(&fx, &plan, "plan_claimed");
}

/// The run ended when it stopped, however late its outcome is known: it does not
/// end an assignment that was made in between. Nobody answered its push, or it
/// died and the daemon went on.
#[test]
fn a_late_answer_does_not_end_an_assignment_made_after_the_run() {
    let stops: [fn(&Fx, &PublishPlan); 2] = [
        |fx, plan| drop(lost(fx, plan)),
        |fx, plan| {
            die(fx, plan, FailPoint::BeforePush);
            fx.forget_locks();
        },
    ];
    for stop in stops {
        let fx = fx();
        let edits: [&[u8]; 2] = [b"first\n", b"second\n"];
        let [(_, first), (loser, second)] = edits.map(|c| edited(&fx, TOOL, "src/index.ts", c));
        ordinary(&fx, &first).unwrap();
        let conflict = ordinary(&fx, &second).unwrap_err().detail.unwrap();
        let conflict = conflict["publish"].as_u64().unwrap();
        let plan = planned(&fx);
        stop(&fx, &plan);

        let (path, assigned) = (rp("src/index.ts"), SystemTime::now());
        strata_publish::assign(fx.store(), conflict, &path, loser.clone()).unwrap();
        world::push_chain(&fx, TOOL, &claim(&fx, &plan).commit.unwrap());
        settle(&fx, TOOL, &plan).unwrap();
        assert_eq!(outcome(&fx, &plan)["paths"], json!(["src/index.ts"]));
        assert!(row(&fx, &plan).ended.expect("ended") <= assigned);
        let left = strata_publish::assigned_to(&fx.store().publishes().unwrap(), &loser);
        assert_eq!(left[&fx.rn(TOOL)], ["src/index.ts"]);
    }
}

/// Any publish of the repo reads origin before it asks for open rows, so it
/// settles the claim of a plan that nobody runs again.
#[test]
fn an_ordinary_publish_settles_the_push_of_a_dropped_commit() {
    let fx = fx();
    let plan = planned(&fx);
    lost(&fx, &plan);
    drop_chain(&fx);
    overtake(&fx);
    assert_eq!(steps(&fx, &plan), [Done, Done, Rejected, Waiting]);
    assert_eq!(outcome(&fx, &plan)["stopped"], "Dropped");
}

/// Only the look at the row goes through every branch of origin.
#[test]
fn a_commit_that_landed_on_a_third_branch_ends_its_push() {
    let fx = fx();
    let plan = planned(&fx);
    lost(&fx, &plan);
    let commit = claim(&fx, &plan).commit.unwrap();
    let to = format!("{commit}:refs/heads/release");
    fx.sb.git(&fx.main(TOOL), &["push", "-q", "origin", &to]);
    fx.git_of(TOOL).fetch("origin", "release").unwrap();
    assert_eq!(recover(&fx, TOOL), NO_ROW);
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
    let left = outcome(&fx, &plan);
    assert_eq!(left["reconciled"]["branch"], "release", "{left:#}");
    assert_eq!(left["push"], json!(PushOutcome::Pushed), "{left:#}");
}

/// A run that failed before it had a commit and could not remove what it had
/// staged (publish.md §6): the row holds the repo until the directory is gone.
#[test]
fn a_staging_directory_that_is_left_keeps_the_row_open() {
    let fx = fx();
    let plan = planned(&fx);
    let (group, at) = (plan.repos[0].group(), SystemTime::now());
    let store = fx.store();
    let id = store
        .claim_plan_repo(&plan.id, &group, None, true, at)
        .unwrap();
    let session = store.session(&group.batches[0].session).unwrap().unwrap();
    let staged = format!(".strata-publish-{TOOL}-{id}");
    let staged = session.manifest.root.join(staged);
    std::fs::create_dir(&staged).unwrap();
    let error = json!({ "code": "Unknown", "detail": { "reason": "cleanup" } });
    let failed = json!({ "commit": null, "push": null, "error": error });
    let (from, to) = (PublishPhase::Running, PublishPhase::Unknown);
    let left = store.set_publish_phase(id, from, to, Some(&failed), at);
    assert!(left.unwrap());

    never_again(&fx, &plan, "publish_unknown");
    assert_eq!(row(&fx, &plan).phase, PublishPhase::Unknown);
    std::fs::remove_dir(&staged).unwrap();
    assert_eq!(recover(&fx, TOOL), [id]);
    let left = outcome(&fx, &plan);
    assert_eq!(left["error"]["detail"]["reason"], "cleanup", "{left:#}");
    assert_eq!(left["stopped"], "Unknown", "the error's code: {left:#}");
    publish(&fx, TOOL, &plan, &[]).unwrap();
    assert_eq!(steps(&fx, &plan), [Done; 4]);
}

#[test]
fn a_rejected_push_leaves_the_commit_for_a_later_one() {
    let fx = fx();
    let plan = planned(&fx);
    world::hook(&fx, TOOL, "echo 'denied by policy' >&2\nexit 1");
    let e = publish(&fx, TOOL, &plan, &[]).unwrap_err();
    assert_eq!(detail_str(&e, "kind"), Some("PushRefused"), "{e:?}");
    world::unhook(&fx, TOOL);
    let rejected = claim(&fx, &plan);
    assert_eq!(steps(&fx, &plan), [Done, Done, Rejected, Waiting]);
    let said = rejected.push_message.as_deref().unwrap();
    assert!(said.contains("denied by policy"), "{said}");
    assert_eq!(outcome(&fx, &plan)["stopped"], "PushRefused");
    let commit = rejected.commit.unwrap();
    assert_eq!(fx.read_ref(TOOL, CHAIN).as_deref(), Some(commit.as_str()));
    never_again(&fx, &plan, "plan_claimed");

    world::push_chain(&fx, TOOL, &commit);
    assert_eq!(recover(&fx, TOOL), NO_ROW);
    let landed = claim(&fx, &plan);
    assert_eq!(steps(&fx, &plan), [Done, Done, Done, Waiting]);
    assert_eq!(landed.commit, Some(commit));
    assert_eq!(landed.push_message, None);
}

/// An ordinary publish of another session. It stands on the chain, and its push
/// sends all of that.
fn overtake(fx: &Fx) {
    let (_, request) = edited(fx, TOOL, "src/other.ts", b"other\n");
    let theirs = ordinary(fx, &request).unwrap();
    assert_eq!(theirs.push, Some(PushOutcome::Pushed));
}

/// A publish without a plan.
fn ordinary(fx: &Fx, request: &ReleaseGroup) -> strata_publish::Result<Published> {
    let (deps, sessions) = (fx.deps_ctx(TOOL), fx.sessions());
    strata_publish::publish(&fx.ctx(&deps, &sessions), request, None)
}

#[test]
fn a_commit_that_another_publish_pushed_along_is_pushed() {
    // One push was never sent, the other was refused.
    let mut died = fx();
    let plan = planned(&died);
    die(&died, &plan, FailPoint::BeforePush);
    world::restart(&mut died, TOOL);
    assert_eq!(steps(&died, &plan), [Done, Done, NotStarted, Waiting]);
    overtake(&died);
    assert_eq!(steps(&died, &plan), [Done, Done, Done, Waiting]);

    let refused = fx();
    let plan = planned(&refused);
    world::hook(&refused, TOOL, "exit 1");
    publish(&refused, TOOL, &plan, &[]).unwrap_err();
    world::unhook(&refused, TOOL);
    assert_eq!(steps(&refused, &plan), [Done, Done, Rejected, Waiting]);
    overtake(&refused);
    assert_eq!(steps(&refused, &plan), [Done, Done, Done, Waiting]);
    assert_eq!(claim(&refused, &plan).push_message, None);
}

#[test]
fn a_copy_that_a_replay_made_proves_the_commit() {
    let mut fx = fx();
    let plan = planned(&fx);
    die(&fx, &plan, FailPoint::AfterRefs);
    let was = claim(&fx, &plan);
    let commit = was.commit.clone().unwrap();
    // Something else got to main first, and the chain was replayed onto it.
    let main = fx.main(TOOL);
    let theirs = fx.sb.commit(&main, &[("theirs", b"theirs\n")], "theirs");
    fx.sb.git(&main, &["cherry-pick", commit.as_str()]);
    let copy = fx.sb.head(&main);
    assert_ne!(copy, commit.as_str());
    for (name, to) in [(CHAIN, &copy), (ANCHOR, &theirs)] {
        fx.sb.git(&main, &["update-ref", name, to]);
    }
    assert_eq!(world::restart(&mut fx, TOOL), [was.publish]);
    assert_eq!(steps(&fx, &plan), [Done, Done, NotStarted, Waiting]);
    assert_eq!(claim(&fx, &plan).commit, Some(commit));
}

#[test]
fn a_chain_that_moved_under_the_run_took_no_commit() {
    let fx = fx();
    let plan = planned(&fx);
    let theirs = fx.read_ref(TOOL, TRACKING).unwrap();
    let paused = seams::pause(fx.git_of(TOOL), PublishFault::PauseAfterCommit);
    let e = std::thread::scope(|sc| {
        let run = sc.spawn(|| publish(&fx, TOOL, &plan, &[]));
        paused.wait_until_paused();
        fx.sb.git(&fx.main(TOOL), &["update-ref", CHAIN, &theirs]);
        paused.release();
        run.join().unwrap().unwrap_err()
    });
    assert_eq!((e.code, reason(&e)), (Code::Unknown, Some("head_moved")));
    // The ref audit says that the ref was not moved by this run.
    assert_eq!(steps(&fx, &plan), [NotStarted; 4]);
    assert_eq!(outcome(&fx, &plan)["commit"], Value::Null);
}

#[test]
fn a_chain_that_tells_nothing_keeps_the_evidence_until_origin_is_asked() {
    let mut fx = fx();
    let plan = planned(&fx);
    die(&fx, &plan, FailPoint::BeforeRefs);
    // The chain has somebody else's commit: neither what the run found there
    // nor what it made. Who moved it, and when?
    let (main, origin) = (fx.main(TOOL), fx.read_ref(TOOL, TRACKING).unwrap());
    let tree = fx.sb.tree_of(&main, &origin);
    let commit = ["commit-tree", &tree, "-p", &origin, "-m", "theirs"];
    let theirs = fx.sb.git(&main, &commit).trim().to_owned();
    for (name, to) in [(CHAIN, &theirs), (ANCHOR, &origin)] {
        fx.sb.git(&main, &["update-ref", name, to]);
    }
    assert_eq!(world::restart(&mut fx, TOOL), NO_ROW);
    assert_eq!(steps(&fx, &plan), [Done, Unknown, NotStarted, NotStarted]);
    assert!(claim(&fx, &plan).commit.is_some());
    assert_eq!(row(&fx, &plan).phase, PublishPhase::Unknown);

    // Neither origin as it is now nor any chain has a commit of this publish,
    // so none ever got to a ref, and the repo may be started again.
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [NotStarted; 4]);
    assert_eq!(claim(&fx, &plan).commit, None);
    assert_eq!(outcome(&fx, &plan)["stopped"], "Interrupted");
    // This plan stood on another chain.
    ran(&fx, TOOL, &[]);
    let e = publish(&fx, TOOL, &plan, &[]).unwrap_err();
    let moved = (Code::HeadMoved, Some("plan_target_moved"));
    assert_eq!((e.code, reason(&e)), moved, "{e:?}");
    assert_eq!(ran(&fx, TOOL, &["commit-tree", "update-ref", "push"]), 0);
}

#[test]
fn a_run_left_behind_in_a_living_daemon_is_settled_by_the_next_one() {
    let fx = fx();
    let plan = planned(&fx);
    die(&fx, &plan, FailPoint::AfterRefs);
    fx.forget_locks();
    // Recovery alone does not touch a row that is still running.
    assert_eq!(recover(&fx, TOOL), NO_ROW);
    assert_eq!(row(&fx, &plan).phase, PublishPhase::Running);
    settle(&fx, TOOL, &plan).unwrap();
    assert_eq!(steps(&fx, &plan), [Done, Done, NotStarted, Waiting]);
    assert_eq!(outcome(&fx, &plan)["stopped"], "Interrupted");
}

#[test]
fn two_runs_at_once_make_one_commit() {
    let fx = fx();
    let plan = planned(&fx);
    let origin = fx.origin_head(TOOL, "main");
    let ends: Vec<Result<Published, StrataError>> = std::thread::scope(|sc| {
        let runs = [(); 2].map(|()| sc.spawn(|| publish(&fx, TOOL, &plan, &[])));
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    let refused: Vec<&StrataError> = ends.iter().filter_map(|e| e.as_ref().err()).collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].code, Code::Busy, "{refused:?}");
    let done = claim(&fx, &plan);
    assert_eq!((done.attempts, steps(&fx, &plan)), (1, [Done; 4]));
    let head = fx.origin_head(TOOL, "main");
    assert_eq!(done.commit.unwrap().as_str(), head);
    assert_eq!(ahead(&fx, &origin, &head), "1");
}
