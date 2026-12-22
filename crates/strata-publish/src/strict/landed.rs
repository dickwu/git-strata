//! Content that needs no commit because an earlier publish holds it.

use strata_gitio::remote_ref;
use strata_types::{Code, PlanLanded};

use crate::{Ctx, Result, chain_ref};

/// Whether the commit that `l` names as its proof, or the copy a replay made of
/// it, is on the publish chain or at origin. A chain that was dropped takes its
/// commits along. Reads the refs as they are; nothing is fetched.
pub fn landed(ctx: &Ctx, l: &PlanLanded) -> Result<bool> {
    let git = ctx.git;
    let branch = &ctx.cfg.publish.branch;
    for name in [chain_ref(branch), remote_ref("origin", branch)] {
        let Some(tip) = git.read_ref(&name)? else {
            continue;
        };
        let held = match git.is_ancestor(&l.commit, &tip) {
            Err(e) if e.code == Code::NoSuchCommit => false,
            held => held?,
        };
        if held {
            return Ok(true);
        }
        let copy = git.landed_copy(l.publish, ctx.repo, &l.session, &l.commit, &tip)?;
        if copy.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}
