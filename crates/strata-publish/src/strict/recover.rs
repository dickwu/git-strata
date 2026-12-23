//! What became of a run that could not say so itself (publish.md, "Claims"):
//! the daemon stopped, a step failed halfway, or nobody answered a push.
//!
//! Git is read and never written. A claim moves on only where the publish
//! chain, origin's tracking ref, the ref audit or the publish row proves how a
//! step ended. A row proves it once [`crate::reconcile`] has closed it: that
//! pass reads more of origin, and it alone can tell that a commit did not land.
//! What nothing proves stays `unknown`, with all that is known about it, and is
//! looked at again after every fetch and push of the repo.

use std::time::SystemTime;

use serde_json::{Value, json};
use strata_gitio::remote_ref;
use strata_store::{PublishPhase, PublishRecord, RefOp, RefOutcome};
use strata_types::{Code, PlanRepo, PlanRepoResult, PlanStep, PlanSteps, PushOutcome, StrataError};

use super::landed::on_ref;
use crate::pending::Scope;
use crate::push::outcome_base_for;
use crate::reconcile::{close, proven, staging_left, stopped_by};
use crate::{Result, chain_ref};

/// `outcome.stopped` of a publish whose run died before it was through: before
/// the chain had its commit, or before the push went out.
pub const INTERRUPTED: &str = "Interrupted";
/// `outcome.stopped` of a publish whose commit a human took off the chain
/// before origin had it.
pub const DROPPED: &str = "Dropped";

/// `push_message` of a push that nobody answered and that did not land.
const LOST: &str = "neither origin nor the publish chain has the commit any more; \
     to publish the change again, prepare a new plan";

/// Settle the open claims of `sc.repo` and close the publish rows they
/// explain. A run that is still going is left alone. Nothing is committed,
/// moved or sent. The caller holds the repo's write lock. Returns the rows
/// closed.
pub fn recover(sc: Scope) -> Vec<u64> {
    let open = match sc.store.open_plan_results(sc.repo) {
        Ok(open) => open,
        Err(e) => {
            tracing::warn!(repo = %sc.repo, error = %e.message, "plan claims not read");
            return Vec::new();
        }
    };
    let closed = open.iter().filter_map(|claim| {
        settle_claim(sc, claim).unwrap_or_else(|e| {
            tracing::warn!(publish = claim.publish, error = %e.message, "plan claim not settled");
            None
        })
    });
    closed.collect()
}

/// `Some`: the publish row that this closed.
fn settle_claim(sc: Scope, claim: &PlanRepoResult) -> Result<Option<u64>> {
    let row = sc.store.publish_record(claim.publish)?;
    let plan = sc.store.publish_plan(&claim.plan)?;
    let pinned = plan.as_ref().and_then(|p| p.repo(sc.repo));
    let (Some(row), Some(pinned)) = (row, pinned) else {
        let message = format!("plan {} is not complete in the store", claim.plan);
        return Err(StrataError::new(Code::Corrupt, message));
    };
    if row.phase == PublishPhase::Running {
        return Ok(None);
    }
    let now = settled(claim, &Seen::of(sc, &row, claim, pinned)?);
    if now.steps != claim.steps {
        let next = PlanRepoResult {
            updated: SystemTime::now(),
            ..now.clone()
        };
        if !sc.store.replace_plan_result(claim, &next)? {
            return Ok(None);
        }
    }
    if row.phase != PublishPhase::Unknown || now.unsettled() {
        return Ok(None);
    }
    if staging_left(sc.store, sc.repo, &row)?.is_some() {
        return Ok(None);
    }
    let outcome = outcome(&row, pinned, &now);
    let closed = close(sc.store, &row, &outcome)?;
    Ok(closed.then_some(claim.publish))
}

/// What is left of a run beside its claim.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// The chain has the commit, or the copy a replay made of it, or the audit
    /// says the ref moved.
    chained: bool,
    /// The chain's ref still is what the run found, or the audit says it was
    /// not moved.
    untouched: bool,
    /// origin has the commit, or a copy of it.
    pushed: bool,
    /// What the remote said when it refused the push.
    refused: Option<String>,
    /// Neither origin nor any chain has the commit, and it cannot land later:
    /// the row was closed on that proof.
    lost: bool,
}

impl Seen {
    fn of(
        sc: Scope,
        row: &PublishRecord,
        claim: &PlanRepoResult,
        pinned: &PlanRepo,
    ) -> Result<Seen> {
        let Some(commit) = &claim.commit else {
            return Ok(Seen::default());
        };
        let audit = sc.store.ref_changes(claim.publish)?;
        let told = |op, outcome| audit.iter().find(|c| c.op == op && c.outcome == outcome);
        // The chain and the remote branch of the plan, whatever the config
        // says by now. origin may have renamed the branch since, and the config
        // may have followed: the commit is at origin there too.
        let branch = &pinned.target.branch;
        let chain = chain_ref(branch);
        let has = |name: &str| match pinned.batches.first() {
            Some(b) => on_ref(sc.git, name, sc.repo, claim.publish, &b.session, commit),
            None => Ok(false),
        };
        let refused = told(RefOp::Push, RefOutcome::Refused);
        Ok(Seen {
            chained: told(RefOp::UpdateRef, RefOutcome::Applied).is_some() || has(&chain)?,
            untouched: told(RefOp::UpdateRef, RefOutcome::HeadMoved).is_some()
                || sc.git.read_ref(&chain)? == claim.replaced,
            pushed: told(RefOp::Push, RefOutcome::Pushed).is_some()
                || proven(row) == Some(true)
                || has(&remote_ref("origin", branch))?
                || (sc.branch != branch && has(&remote_ref("origin", sc.branch))?),
            refused: refused.map(|c| c.detail.clone().unwrap_or_default()),
            lost: proven(row) == Some(false),
        })
    }
}

/// How far the run got, by what is left of it. A step that has an end keeps
/// it; only a push that did not land can still land later.
fn settled(claim: &PlanRepoResult, seen: &Seen) -> PlanRepoResult {
    use PlanStep::{Done, NotRequested, NotStarted, Rejected, Running, Unknown, Waiting};
    let was = claim.steps;
    let chain = match was.chain {
        // origin gets nothing that is not on the chain.
        Running | Unknown if seen.chained || seen.pushed => Done,
        Running | Unknown if seen.untouched || seen.lost => NotStarted,
        Running => Unknown,
        ended => ended,
    };
    let steps = PlanSteps { chain, ..was };
    if chain == NotStarted {
        // A commit that no ref names is nothing: the repo may be started again.
        return PlanRepoResult {
            steps: PlanSteps {
                commit: NotStarted,
                ..steps
            },
            commit: None,
            replaced: None,
            ..claim.clone()
        };
    }
    if chain == Unknown {
        return PlanRepoResult {
            steps,
            ..claim.clone()
        };
    }
    let push = match was.push {
        NotRequested | Done => was.push,
        _ if seen.pushed => Done,
        Running | Unknown if seen.refused.is_some() || seen.lost => Rejected,
        Running => Unknown,
        ended => ended,
    };
    let said = claim.push_message.clone().or_else(|| seen.refused.clone());
    let said = said.or_else(|| seen.lost.then(|| LOST.to_owned()));
    PlanRepoResult {
        steps: PlanSteps {
            push,
            // The daemon's catch-up moves the sessions from here on.
            rebase: match was.rebase {
                NotStarted | Running => Waiting,
                ended => ended,
            },
            ..steps
        },
        push_message: said.filter(|_| push == Rejected),
        ..claim.clone()
    }
}

/// The outcome of a row whose run did not close it. What the run left in it
/// (its error, its warnings) stays.
fn outcome(row: &PublishRecord, pinned: &PlanRepo, now: &PlanRepoResult) -> Value {
    let left = row.outcome.clone().filter(Value::is_object);
    let mut o = left.unwrap_or_else(|| outcome_base_for(&now.repo));
    o["plan"] = json!(now.plan);
    o["message_source"] = json!(pinned.message.source);
    o["commit"] = json!(now.commit);
    o["push"] = push_json(now);
    if now.delivered() {
        o["paths"] = pinned.diff.iter().map(|c| json!(c.path)).collect();
    }
    o["recovered"] = json!(now.steps);
    if now.steps.push == PlanStep::Rejected {
        o["stopped"] = json!(Code::PushRefused.as_str());
        o["message"] = json!(now.push_message);
    } else if !now.delivered() {
        o["stopped"] = json!(stopped_by(&o));
    } else if now.steps.push == PlanStep::NotStarted {
        o["stopped"] = json!(INTERRUPTED);
    }
    o
}

/// The push of `result` the way a publish reports one; null: none was sent.
pub fn push_json(result: &PlanRepoResult) -> Value {
    let sent = match result.steps.push {
        PlanStep::Done => PushOutcome::Pushed,
        PlanStep::Rejected => PushOutcome::Refused(result.push_message.clone().unwrap_or_default()),
        PlanStep::Running | PlanStep::Unknown => PushOutcome::Unknown,
        _ => return Value::Null,
    };
    json!(sent)
}

#[cfg(test)]
mod tests {
    use PlanStep::{Done, NotRequested, NotStarted, Rejected, Running, Unknown, Waiting};
    use strata_types::{CommitOid, PlanId, RepoName};

    use super::*;

    fn claim(commit: PlanStep, chain: PlanStep, push: PlanStep) -> PlanRepoResult {
        let oid = |c: &str| CommitOid::try_from(c.repeat(40)).unwrap();
        PlanRepoResult {
            plan: PlanId::try_from("plan-abcdefgh".to_owned()).unwrap(),
            repo: RepoName::try_from("app".to_owned()).unwrap(),
            publish: 3,
            attempts: 1,
            steps: PlanSteps {
                commit,
                chain,
                push,
                rebase: NotStarted,
                auto_close: NotStarted,
            },
            commit: (commit == Done).then(|| oid("7")),
            replaced: Some(oid("1")),
            push_message: (push == Rejected).then(|| "denied".to_owned()),
            claimed: SystemTime::UNIX_EPOCH,
            updated: SystemTime::UNIX_EPOCH,
        }
    }

    fn nothing() -> Seen {
        Seen::default()
    }

    /// The commit was on the chain, or never got there, and is nowhere now.
    fn lost() -> Seen {
        Seen {
            lost: true,
            ..nothing()
        }
    }

    #[test]
    fn only_proof_ends_a_ref_update() {
        let chained = Seen {
            chained: true,
            ..nothing()
        };
        let untouched = Seen {
            untouched: true,
            ..nothing()
        };
        // The commit is there, whatever the ref held before.
        let both = Seen {
            chained: true,
            untouched: true,
            ..nothing()
        };
        // origin has nothing that was not on the chain.
        let pushed = Seen {
            pushed: true,
            ..nothing()
        };
        for was in [Running, Unknown] {
            let open = claim(Done, was, NotStarted);
            let sent = settled(&open, &pushed);
            assert_eq!((sent.steps.chain, sent.steps.push), (Done, Done));
            for seen in [&chained, &both] {
                let now = settled(&open, seen);
                assert_eq!((now.steps.chain, now.steps.push), (Done, NotStarted));
                assert_eq!(now.steps.rebase, Waiting);
                assert_eq!(now.commit, open.commit);
            }
            let free = settled(&open, &untouched);
            assert_eq!(free.steps, claim(NotStarted, NotStarted, NotStarted).steps);
            assert_eq!((free.commit, free.replaced), (None, None));
            let gone = settled(&open, &lost());
            assert_eq!(gone.steps, claim(NotStarted, NotStarted, NotStarted).steps);
            assert_eq!((gone.commit, gone.replaced), (None, None));

            let untold = settled(&open, &nothing());
            assert_eq!(untold.steps.chain, Unknown);
            assert_eq!(
                (untold.commit, untold.replaced),
                (open.commit, open.replaced)
            );
        }
        // It died before there was a commit.
        let early = settled(&claim(Running, NotStarted, NotRequested), &nothing());
        let steps = claim(NotStarted, NotStarted, NotRequested).steps;
        assert_eq!(early.steps, steps);
    }

    #[test]
    fn only_proof_ends_a_push() {
        let pushed = Seen {
            pushed: true,
            ..nothing()
        };
        let refused = Seen {
            refused: Some("denied".into()),
            ..nothing()
        };
        let cases = [
            (Running, &nothing(), Unknown),
            (Unknown, &nothing(), Unknown),
            (Rejected, &nothing(), Rejected),
            (Done, &nothing(), Done),
            (NotStarted, &nothing(), NotStarted),
            (Running, &refused, Rejected),
            (Unknown, &refused, Rejected),
            (Running, &lost(), Rejected),
            (Unknown, &lost(), Rejected),
            (NotStarted, &lost(), NotStarted),
            (Running, &pushed, Done),
            (Unknown, &pushed, Done),
            // Somebody pushed the commit later.
            (Rejected, &pushed, Done),
            (NotStarted, &pushed, Done),
            (NotRequested, &pushed, NotRequested),
        ];
        for (was, seen, end) in cases {
            let now = settled(&claim(Done, Done, was), seen);
            assert_eq!(now.steps.push, end, "{was:?} {seen:?}");
            assert_eq!(now.steps.chain, Done, "{was:?} {seen:?}");
            assert_eq!(now.push_message.is_some(), end == Rejected, "{was:?}");
        }
    }
}
