//! Strict publish plans (publish.md, "Strict publish plans").
//!
//! [`prepare`] pins all that one repo of a publish depends on and builds the
//! tree it would commit: no publish row, no commit, no push. A run of the plan
//! reads every pinned fact again under the locks and commits that very tree,
//! or it refuses and names what moved. A changed fact is never filled in: the
//! way on is a new plan and a new review.

mod hold;
mod landed;
mod prepare;
mod source;

use strata_overlay::Overlay;
use strata_types::{RepoName, SessionId};

use crate::push::{reconcile_unknown, unknown_with};
use crate::{Ctx, Result};

pub use hold::{Run, inspect, publish, refusal, verify};
pub use landed::landed;
pub use prepare::{Ask, prepare};
pub use source::files;

/// The command that makes a plan; every refusal of one names it as its `fix`.
pub const PREPARE: &str = "git-strata publish --prepare";

/// What a session's workspace of a repo holds against its base right now: a
/// full scan. Called with the session's queue place held.
pub type Scan<'a> = &'a dyn Fn(&SessionId, &RepoName) -> Result<Overlay>;

/// Look at origin again for the publishes of `ctx.repo` whose outcome nobody
/// knows. One whose commit is there now closes; nothing is sent or replayed.
pub fn settle(ctx: &Ctx) {
    reconcile_unknown(ctx);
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
