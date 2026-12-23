//! What a run of a plan writes down about itself (publish.md, "Claims"): a step
//! before git or the remote can see it, and its end right after. The claim is
//! therefore never ahead of git, and what a crash leaves behind it is one step
//! at most, which [`super::recover`] reads back.

use std::time::SystemTime;

use serde_json::json;
use strata_types::{
    CommitOid, PlanRepoResult, PlanStep, PlanSteps, PushOutcome, ReleaseGroup, SessionId,
    StrataError,
};

use super::Run;
use crate::push::unknown_with;
use crate::rebase::RebaseReport;
use crate::{Ctx, Result};

/// How moving the sessions onto the commit ended. The daemon catches up on a
/// session that did not move.
pub(crate) fn rebased(post: &Result<()>, reports: &[(SessionId, RebaseReport)]) -> PlanStep {
    let moved = |report: &RebaseReport| matches!(report, RebaseReport::Moved { .. });
    match post {
        Err(_) => PlanStep::Unknown,
        Ok(()) if reports.iter().all(|(_, report)| moved(report)) => PlanStep::Done,
        Ok(()) => PlanStep::Waiting,
    }
}

impl Run<'_> {
    /// Record the publish and claim `ctx.repo` for it, before anything is
    /// written to git. A repo that another run has, or that has its commit, is
    /// refused. The caller holds the queue places of the sessions: one may have
    /// gone while a human was asked, and none goes from here on.
    pub(crate) fn claim(
        &self,
        ctx: &Ctx,
        group: &ReleaseGroup,
        message: Option<&str>,
    ) -> Result<u64> {
        self.present(ctx)?;
        let (plan, push) = (&self.plan.id, ctx.cfg.publish.push);
        let at = SystemTime::now();
        ctx.store.claim_plan_repo(plan, group, message, push, at)
    }
}

/// The claim that publish `id` holds. An ordinary publish has none, and then
/// every step here writes nothing.
#[derive(Clone, Copy)]
pub(crate) struct Claim<'a> {
    pub ctx: &'a Ctx<'a>,
    pub run: Option<&'a Run<'a>>,
    pub id: u64,
}

impl Claim<'_> {
    /// The commit object exists, and the chain's ref moves from `replaced` to
    /// it next. After an error the ref must not move.
    pub(crate) fn committed(&self, commit: &CommitOid, replaced: Option<&CommitOid>) -> Result<()> {
        self.write(|was| PlanRepoResult {
            steps: PlanSteps {
                commit: PlanStep::Done,
                chain: PlanStep::Running,
                ..was.steps
            },
            commit: Some(commit.clone()),
            replaced: replaced.cloned(),
            ..was.clone()
        })
    }

    /// The chain has the commit: the repo is delivered.
    pub(crate) fn chained(&self) -> Result<()> {
        self.step(|steps| PlanSteps {
            chain: PlanStep::Done,
            ..steps
        })
    }

    /// The push goes out next. After an error it must not.
    pub(crate) fn pushing(&self) -> Result<()> {
        self.step(|steps| PlanSteps {
            push: PlanStep::Running,
            ..steps
        })
    }

    /// What became of the push. The commit stays what it is, whatever the
    /// remote said.
    pub(crate) fn pushed(&self, sent: &Result<PushOutcome>) {
        let (push, said) = match sent {
            Ok(PushOutcome::Pushed) => (PlanStep::Done, None),
            Ok(PushOutcome::Refused(m)) => (PlanStep::Rejected, Some(m.clone())),
            Ok(PushOutcome::Unknown) | Err(_) => (PlanStep::Unknown, None),
        };
        self.note(self.write(|was| PlanRepoResult {
            steps: PlanSteps { push, ..was.steps },
            push_message: said,
            ..was.clone()
        }));
    }

    pub(crate) fn rebase(&self, rebase: PlanStep) {
        self.note(self.step(|steps| PlanSteps { rebase, ..steps }));
    }

    /// Git has moved on already, so a claim that could not follow is only
    /// logged: [`super::recover`] finds it open and reads git.
    fn note(&self, written: Result<()>) {
        if let Err(e) = written {
            tracing::warn!(publish = self.id, error = %e.message, "a plan's claim was not updated");
        }
    }

    fn step(&self, next: impl FnOnce(PlanSteps) -> PlanSteps) -> Result<()> {
        self.write(|was| PlanRepoResult {
            steps: next(was.steps),
            ..was.clone()
        })
    }

    fn write(&self, next: impl FnOnce(&PlanRepoResult) -> PlanRepoResult) -> Result<()> {
        let Some(run) = self.run else {
            return Ok(());
        };
        let held = self.ctx.store.plan_results(&run.plan.id)?;
        let was = held
            .iter()
            .find(|r| r.repo == *self.ctx.repo && r.publish == self.id)
            .ok_or_else(|| self.lost())?;
        let next = PlanRepoResult {
            updated: SystemTime::now(),
            ..next(was)
        };
        match self.ctx.store.replace_plan_result(was, &next)? {
            true => Ok(()),
            false => Err(self.lost()),
        }
    }

    fn lost(&self) -> StrataError {
        let message = "the plan's claim is not this publish's any more";
        let detail = json!({ "publish": self.id, "repo": self.ctx.repo });
        unknown_with("claim_lost", message, None, detail)
    }
}
