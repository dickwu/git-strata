//! What became of each repo of a plan, read from the claims its runs left in
//! the store. Nothing here asks git what a run did: a claim that is open is
//! settled by `strata_publish::strict`, under the repo's lock.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use serde::Serialize;
use serde_json::{Value, json};
use strata_publish::strict::{DROPPED, INTERRUPTED, prepare_again, push_json};
use strata_publish::{Place, place_of};
use strata_store::{Lifecycle, PendingSource, PublishPhase, PublishRecord, RebasePending};
use strata_types::{
    Batch, Code, PlanLanded, PlanRepo, PlanRepoResult, PlanStep, PlanSteps, PublishPlan, RepoName,
    serde_rfc3339,
};

use crate::Result;
use crate::handlers::{git_of, never_sent, refresh_refused, with_unsent};
use crate::startup::Core;

/// How far the runs got in one repo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    /// Nothing of it was delivered: a run may start it.
    NotStarted,
    /// A run has it right now.
    Running,
    /// The commit is on the local chain, and the repo does not push.
    Committed,
    /// The commit is on the local chain, and no push was sent.
    CommittedNotPushed,
    Pushed,
    /// The commit is on the local chain; the remote refused it.
    Rejected,
    /// A run ended without an answer: what it did is not known.
    Unknown,
}

pub(super) struct RepoProgress {
    pub state: State,
    /// What the last run left, as an `already_published` entry.
    pub entry: Value,
    /// `execution` of the reply.
    pub execution: Value,
}

impl RepoProgress {
    /// It has its commit, so no run starts it again.
    pub fn is_done(&self) -> bool {
        use State::{Committed, CommittedNotPushed, Pushed, Rejected};
        let done = [Committed, CommittedNotPushed, Pushed, Rejected];
        done.contains(&self.state)
    }

    fn unclaimed() -> RepoProgress {
        let state = State::NotStarted;
        RepoProgress {
            state,
            entry: Value::Null,
            execution: json!({
                "state": state, "publish": null, "commit": null, "push": null,
                "attempts": 0, "steps": null, "stopped": null, "claimed": null, "updated": null,
            }),
        }
    }
}

/// One entry for every repo of the plan.
pub(super) type Progress = BTreeMap<RepoName, RepoProgress>;

/// `live`: a run of the plan is going on. Without one, whatever still reads as
/// running was left so by a run that died.
pub(super) fn of(core: &Core, plan: &PublishPlan, live: bool) -> Result<Progress> {
    let claims = core.store.plan_results(&plan.id)?;
    let repos = plan.repos.iter().map(|pinned| {
        let claim = claims.iter().find(|c| c.repo == pinned.repo);
        let progress = match claim {
            Some(claim) => claimed(core, plan, pinned, claim, live)?,
            None => RepoProgress::unclaimed(),
        };
        Ok((pinned.repo.clone(), progress))
    });
    repos.collect()
}

fn claimed(
    core: &Core,
    plan: &PublishPlan,
    pinned: &PlanRepo,
    claim: &PlanRepoResult,
    live: bool,
) -> Result<RepoProgress> {
    let row = core.store.publish_record(claim.publish)?;
    let phase = row.as_ref().map_or(PublishPhase::Unknown, |r| r.phase);
    let entry = entry(core, pinned, claim);
    let entry = or_dropped(core, plan, &pinned.repo, row.as_ref(), entry);
    let outcome = row.and_then(|r| r.outcome).unwrap_or(Value::Null);
    // Whether the commit was dropped is asked anew for every answer: the row may
    // say so, and somebody may have brought it to origin since.
    let stopped = match &outcome["stopped"] {
        _ if entry["stopped"] == DROPPED => &entry["stopped"],
        told if *told == DROPPED => &Value::Null,
        told => told,
    };
    let state = match state(&claim.steps, phase, live) {
        // Somebody else's push has landed it since.
        State::Rejected | State::CommittedNotPushed if entry["push"]["kind"] == "Pushed" => {
            State::Pushed
        }
        state => state,
    };
    let execution = json!({
        "state": state,
        "publish": claim.publish,
        "commit": claim.commit,
        "push": entry["push"],
        "attempts": claim.attempts,
        "steps": steps(core, pinned, claim, state, live)?,
        "stopped": stopped,
        "claimed": serde_rfc3339::format(&claim.claimed).ok(),
        "updated": serde_rfc3339::format(&claim.updated).ok(),
    });
    Ok(RepoProgress {
        state,
        entry,
        execution,
    })
}

fn state(steps: &PlanSteps, phase: PublishPhase, live: bool) -> State {
    match (phase, steps.chain, steps.push) {
        (PublishPhase::Running, ..) if live => State::Running,
        // The run has ended, and nothing of it is on the chain.
        (PublishPhase::Done, PlanStep::NotStarted, _) => State::NotStarted,
        (PublishPhase::Running, ..) => State::Unknown,
        (_, PlanStep::Done, PlanStep::NotRequested) => State::Committed,
        (_, PlanStep::Done, PlanStep::NotStarted) => State::CommittedNotPushed,
        (_, PlanStep::Done, PlanStep::Done) => State::Pushed,
        (_, PlanStep::Done, PlanStep::Rejected) => State::Rejected,
        _ => State::Unknown,
    }
}

fn entry(core: &Core, pinned: &PlanRepo, claim: &PlanRepoResult) -> Value {
    let entry = json!({
        "repo": pinned.repo,
        "publish": claim.publish,
        "commit": claim.commit,
        "message_source": pinned.message.source,
        "push": push_json(claim),
    });
    let unsent = claim.delivered() && claim.steps.push == PlanStep::NotStarted;
    let entry = with_unsent(entry, unsent);
    match pinned.group().batches.first() {
        Some(batch) => refresh_refused(core, batch, entry),
        None => entry,
    }
}

/// `entry`, whose commit publish `row` made in `repo`, marked when that commit was
/// dropped. What is left then is a new plan.
pub(super) fn or_dropped(
    core: &Core,
    plan: &PublishPlan,
    repo: &RepoName,
    row: Option<&PublishRecord>,
    mut entry: Value,
) -> Value {
    if is_dropped(core, repo, row, &entry) {
        entry["stopped"] = json!(DROPPED);
        entry["fix"] = json!(again(plan, repo));
    }
    entry
}

/// Whether no push can send the commit of `entry`, which publish `row` made in
/// `repo`: origin does not have it, and a human took it off the chain. A git that
/// does not tell proves nothing.
fn is_dropped(core: &Core, repo: &RepoName, row: Option<&PublishRecord>, entry: &Value) -> bool {
    let unpushed = entry["push"]["kind"] == "Refused" || never_sent(entry);
    let gone = |row| {
        let place = git_of(core, repo).and_then(|git| place_of(&core.store, git, repo, row));
        matches!(place, Ok(Place::Nowhere { .. }))
    };
    unpushed && row.is_some_and(gone)
}

/// The command for a new plan of what `plan` lost with the chain of `repo`: its
/// own commit, and what was not at origin yet when the plan found it there.
fn again(plan: &PublishPlan, repo: &RepoName) -> String {
    let own: Vec<&PlanRepo> = plan.repo(repo).into_iter().collect();
    let found = plan.landed.iter().filter(|l| l.repo == *repo);
    prepare_again(&own, found.filter(|l| l.push["kind"] != "Pushed"))
}

/// The entries of all that had landed when the plan was made, in its order. A
/// plan can have many files of one publish, and git is asked about its commit once.
pub(super) fn all_landed(core: &Core, plan: &PublishPlan) -> Vec<Value> {
    let mut dropped = BTreeMap::new();
    let entries = plan.landed.iter().map(|l| {
        let mut entry = landed(core, l);
        let gone = dropped.entry(l.publish).or_insert_with(|| {
            let row = core.store.publish_record(l.publish).ok().flatten();
            is_dropped(core, &l.repo, row.as_ref(), &entry)
        });
        if *gone {
            entry["stopped"] = json!(DROPPED);
        }
        entry
    });
    entries.collect()
}

/// The entry of content that had landed when the plan was made, with its push as
/// it stands by now.
pub(super) fn landed(core: &Core, l: &PlanLanded) -> Value {
    let batch = Batch {
        session: l.session.clone(),
        repo: l.repo.clone(),
        checkpoint: l.checkpoint,
        paths: vec![l.path.clone()],
    };
    let entry = json!({
        "repo": l.repo,
        "publish": l.publish,
        "commit": l.commit,
        "push": l.push,
    });
    // Why a plan saw no push is in the row. One that it saw was sent.
    let unsent = l.push.is_null() && {
        let row = core.store.publish_record(l.publish).ok().flatten();
        let stopped = row.and_then(|r| r.outcome?.get("stopped").cloned());
        stopped.is_some_and(|s| s == INTERRUPTED)
    };
    refresh_refused(core, &batch, with_unsent(entry, unsent))
}

/// The steps as they stand by now. After a run the daemon's catch-up moves a
/// session that had to wait, and a later push closes one; neither writes to
/// the claim. A step nobody is at any more did not run on: it is unknown,
/// except where nothing was delivered.
fn steps(
    core: &Core,
    pinned: &PlanRepo,
    claim: &PlanRepoResult,
    state: State,
    live: bool,
) -> Result<PlanSteps> {
    let was = claim.steps;
    if state == State::Running {
        return Ok(was);
    }
    let ended = |step| match step {
        PlanStep::Running if state == State::NotStarted => PlanStep::NotStarted,
        PlanStep::Running => PlanStep::Unknown,
        step => step,
    };
    let (rebase, auto_close) = match claim.delivered() {
        true => (
            rebase_now(core, pinned, claim)?,
            close_now(core, pinned, claim, live)?,
        ),
        false => (was.rebase, was.auto_close),
    };
    Ok(PlanSteps {
        commit: ended(was.commit),
        chain: ended(was.chain),
        push: match state {
            State::Pushed => PlanStep::Done,
            _ => ended(was.push),
        },
        rebase,
        auto_close,
    })
}

/// A session that still has to move has a pending rebase. One that stands on
/// the commit may wait for a later one: that is not about this plan. Nor is a row
/// that main-follow made. It makes none while the session has one of its own
/// publish, so the session has moved, maybe to a copy of the commit, and can be
/// behind main for days. A commit that git has dropped by now has nobody on it.
fn rebase_now(core: &Core, pinned: &PlanRepo, claim: &PlanRepoResult) -> Result<PlanStep> {
    let (PlanStep::Running | PlanStep::Waiting | PlanStep::Unknown, Some(commit)) =
        (claim.steps.rebase, &claim.commit)
    else {
        return Ok(claim.steps.rebase);
    };
    let repo = &pinned.repo;
    for batch in &pinned.batches {
        let pending = core.store.rebase_pending_of(&batch.session, repo)?;
        let follows_main =
            |p: &RebasePending| p.source == PendingSource::Main && p.planned_publish.is_none();
        if pending.as_ref().is_none_or(follows_main) {
            continue;
        }
        let session = core.store.session(&batch.session)?;
        let head = session.and_then(|s| s.manifest.repos.get(repo).map(|ws| ws.head.clone()));
        let Some(head) = head else {
            continue;
        };
        let moved = match git_of(core, repo)?.is_ancestor(commit, &head) {
            Err(e) if e.code == Code::NoSuchCommit => false,
            moved => moved?,
        };
        if !moved {
            return Ok(PlanStep::Waiting);
        }
    }
    Ok(PlanStep::Done)
}

fn close_now(
    core: &Core,
    pinned: &PlanRepo,
    claim: &PlanRepoResult,
    live: bool,
) -> Result<PlanStep> {
    let was = claim.steps.auto_close;
    let left = still_open(was, live);
    if !matches!(was, PlanStep::Running | PlanStep::Waiting) || left == PlanStep::Running {
        return Ok(left);
    }
    for batch in &pinned.batches {
        let session = core.store.session(&batch.session)?;
        if session.is_some_and(|s| s.lifecycle != Lifecycle::Removed) {
            return Ok(left);
        }
    }
    Ok(PlanStep::Done)
}

/// The close of sessions that are still there. A run that died at it closed
/// none of them, and nobody has said why one should stay open.
fn still_open(was: PlanStep, live: bool) -> PlanStep {
    match was {
        PlanStep::Running if !live => PlanStep::NotStarted,
        was => was,
    }
}

/// Write down how the close of the sessions stands, repo by repo; where it is
/// done, it stays so. The commits are delivered by now, so a claim that cannot
/// be written is only logged.
pub(super) fn note_close(core: &Core, plan: &PublishPlan, step: impl Fn(&PlanRepo) -> PlanStep) {
    let open = |claim: &PlanRepoResult| claim.steps.auto_close != PlanStep::Done;
    let write = || -> Result<()> {
        let claims = core.store.plan_results(&plan.id)?;
        for claim in claims.into_iter().filter(open) {
            let Some(pinned) = plan.repo(&claim.repo) else {
                continue;
            };
            let next = PlanRepoResult {
                steps: PlanSteps {
                    auto_close: step(pinned),
                    ..claim.steps
                },
                updated: SystemTime::now(),
                ..claim.clone()
            };
            if next.steps != claim.steps {
                core.store.replace_plan_result(&claim, &next)?;
            }
        }
        Ok(())
    };
    if let Err(e) = write() {
        tracing::warn!(plan = %plan.id, error = %e.message, "the close of a plan's sessions was not recorded");
    }
}

/// The step of `pinned` by `auto_close.sessions` of the reply.
pub(super) fn closed(pinned: &PlanRepo, sessions: &Value) -> PlanStep {
    let own = || pinned.batches.iter().map(|b| &sessions[b.session.as_str()]);
    if own().all(|s| s["closed"] == true) {
        PlanStep::Done
    } else if own().all(|s| s["closed"] == true || s["reasons"] == json!(["disabled"])) {
        PlanStep::NotRequested
    } else {
        PlanStep::Waiting
    }
}

pub(super) fn done(progress: &Progress) -> BTreeSet<RepoName> {
    repos(progress, RepoProgress::is_done)
}

pub(super) fn dropped(progress: &Progress) -> BTreeSet<RepoName> {
    repos(progress, |p| p.entry["stopped"] == DROPPED)
}

fn repos(progress: &Progress, are: impl Fn(&RepoProgress) -> bool) -> BTreeSet<RepoName> {
    let found = progress.iter().filter(|(_, p)| are(p));
    found.map(|(repo, _)| repo.clone()).collect()
}

/// The repos a run may start, in the plan's order.
pub(super) fn open<'p>(plan: &'p PublishPlan, progress: &Progress) -> Vec<&'p RepoName> {
    let names = plan.repos.iter().map(|r| &r.repo);
    names
        .filter(|repo| progress[*repo].state == State::NotStarted)
        .collect()
}

/// A combined check also reads each delivered participant. Verify that
/// version on resume without starting its checks or delivery again.
pub(super) fn to_check<'p>(plan: &'p PublishPlan, open: &[&'p RepoName]) -> Vec<&'p RepoName> {
    if open.is_empty() {
        return Vec::new();
    }
    let landed = plan.landed.iter().map(|l| &l.repo);
    let landed: BTreeSet<&RepoName> = landed.filter(|r| plan.repo(r).is_none()).collect();
    let delivered = plan
        .repos
        .iter()
        .filter(|part| part.validation.is_some() && !open.contains(&&part.repo))
        .map(|part| &part.repo);
    open.iter()
        .copied()
        .chain(landed)
        .chain(delivered)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_goes_on_only_while_its_run_does() {
        use PlanStep::{NotStarted, Running, Waiting};
        assert_eq!(still_open(Running, true), Running);
        assert_eq!(still_open(Running, false), NotStarted);
        for live in [true, false] {
            assert_eq!(still_open(Waiting, live), Waiting);
        }
    }

    #[test]
    fn a_repo_is_what_its_ref_and_its_push_add_up_to() {
        use PlanStep::{Done, NotRequested, NotStarted, Rejected, Running, Unknown};
        let steps = |chain, push| PlanSteps {
            commit: Done,
            chain,
            push,
            rebase: NotStarted,
            auto_close: NotStarted,
        };
        let ended = |chain, push, phase| state(&steps(chain, push), phase, false);
        for (chain, push, want) in [
            (NotStarted, NotStarted, State::NotStarted),
            (Done, NotRequested, State::Committed),
            (Done, NotStarted, State::CommittedNotPushed),
            (Done, Done, State::Pushed),
            (Done, Rejected, State::Rejected),
            (Done, Unknown, State::Unknown),
        ] {
            let got = ended(chain, push, PublishPhase::Done);
            assert_eq!(got, want, "{chain:?} {push:?}");
        }
        // The push has its answer; what failed after it is not about it.
        assert_eq!(ended(Done, Done, PublishPhase::Unknown), State::Pushed);
        // Not settled yet: nobody may take the repo for untouched.
        for chain in [NotStarted, Running, Unknown] {
            let got = ended(chain, NotStarted, PublishPhase::Unknown);
            assert_eq!(got, State::Unknown, "{chain:?}");
        }
        let going = steps(Done, Running);
        assert_eq!(state(&going, PublishPhase::Running, true), State::Running);
        assert_eq!(state(&going, PublishPhase::Running, false), State::Unknown);
    }
}
