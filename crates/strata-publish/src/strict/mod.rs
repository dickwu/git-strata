//! Strict publish plans (publish.md, "Strict publish plans").
//!
//! [`prepare`] pins all that one repo of a publish depends on and builds the
//! tree it would commit: no publish row, no commit, no push. A run of the plan
//! reads every pinned fact again under the locks and commits that very tree,
//! or it refuses and names what moved. A changed fact is never filled in: the
//! way on is a new plan and a new review.

mod claim;
pub mod group;
mod hold;
mod landed;
mod prepare;
mod recover;
mod source;

use strata_overlay::Overlay;
use strata_store::PublishPhase;
use strata_types::{Code, PlanRepoResult, PublishPlan, RepoName, SessionId};

use crate::pending::Scope;
use crate::push::{fetch_branch, unknown_with};
use crate::reconcile::{Tip, settle_or_warn};
use crate::{Ctx, Result};

pub use hold::{Run, inspect, prepare_again, publish, refusal, verify};
pub use landed::landed;
pub use prepare::{Ask, prepare, prepare_for_group};
pub use recover::{DROPPED, INTERRUPTED, push_json, recover};
pub use source::files;

pub(crate) use claim::{Claim, rebased};
pub(crate) use prepare::workspace;

/// The command that makes a plan; every refusal of one names it as its `fix`.
pub const PREPARE: &str = "git-strata publish --prepare";
pub const PREPARE_GROUP: &str = "git-strata publish --prepare --validate-group";

/// What a session's workspace of a repo holds against its base right now: a
/// full scan. Called with the session's queue place held.
pub type Scan<'a> = &'a dyn Fn(&SessionId, &RepoName) -> Result<Overlay>;

/// Find out what became of `plan` in `ctx.repo`, for a caller that no other
/// run of the plan goes on beside: a publish of it that still runs was left by
/// a run that died. origin is asked for the branch the plan pushes to, and when
/// that one is gone, for the one the repo publishes to by now; nothing is sent
/// or done again. An error: origin was not asked, and what is here does not
/// tell. `Ok` with the claim still open: origin does not tell either.
pub fn settle(ctx: &Ctx, plan: &PublishPlan) -> Result<()> {
    let claim = || -> Result<Option<PlanRepoResult>> {
        let mut claims = ctx.store.plan_results(&plan.id)?.into_iter();
        Ok(claims.find(|c| c.repo == *ctx.repo))
    };
    let (Some(pinned), Some(left)) = (plan.repo(ctx.repo), claim()?) else {
        return Ok(());
    };
    // Such a run ended with the last step it wrote, not now: an assignment made
    // since then is not one it can end.
    let (from, to) = (PublishPhase::Running, PublishPhase::Unknown);
    ctx.store
        .set_publish_phase(left.publish, from, to, None, left.updated)?;
    let asked = ctx.locks.with_repo(ctx.repo, &mut || {
        let today = &ctx.cfg.publish.branch;
        let gone = |r: &Result<Tip>| matches!(r, Err(e) if e.code == Code::NoSuchBranch);
        let read = |branch: &String| Ok((branch.clone(), fetch_branch(ctx, branch)?));
        let own = read(&pinned.target.branch);
        let fetched = if gone(&own) { read(today) } else { own };
        let fresh = fetched.as_ref().map_or(&[][..], std::slice::from_ref);
        settle_or_warn(ctx.store, ctx.git, ctx.repo, today, fresh);
        // That there is no such branch is what origin answers.
        if gone(&fetched) {
            return Ok(());
        }
        fetched.map(|_| ())
    });
    match claim()? {
        Some(open) if open.unsettled() => asked?,
        _ => Ok(()),
    }
}

/// [`recover`], when the repo has something open.
fn recover_now(ctx: &Ctx) {
    let open = ctx.store.open_plan_results(ctx.repo);
    if open.is_ok_and(|open| open.is_empty()) {
        return;
    }
    let locked = ctx.locks.with_repo(ctx.repo, &mut || {
        recover(Scope::of(ctx));
        Ok(())
    });
    if let Err(e) | Ok(Err(e)) = locked {
        tracing::warn!(repo = %ctx.repo, error = %e.message, "plan claims not settled");
    }
}

/// `f` with the queue places of `sessions` and the repo's write lock held.
fn locked<T>(ctx: &Ctx, sessions: &[SessionId], f: impl Fn() -> Result<T>) -> Result<T> {
    let mut out = None;
    ctx.locks.with_sessions(sessions, &mut || {
        ctx.locks.with_repo(ctx.repo, &mut || {
            out = Some(f()?);
            Ok(())
        })?
    })??;
    out.ok_or_else(|| unknown_with("lock", "the locks never ran", None, serde_json::json!({})))
}
