//! Where a commit of an earlier publish is by now.

use strata_gitio::{Git, remote_ref};
use strata_types::{Code, CommitOid, PlanLanded, RepoName, SessionId};

use crate::{Ctx, Result, chain_ref};

/// Whether the commit that `l` names as its proof, or the copy a replay made of
/// it, is on the publish chain or at origin. A chain that was dropped takes its
/// commits along. Reads the refs as they are; nothing is fetched.
pub fn landed(ctx: &Ctx, l: &PlanLanded) -> Result<bool> {
    let branch = &ctx.cfg.publish.branch;
    for name in [chain_ref(branch), remote_ref("origin", branch)] {
        if on_ref(ctx.git, &name, ctx.repo, l.publish, &l.session, &l.commit)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the ref `name` contains `commit`, which publish `id` made with
/// content of `session`, or the copy a replay made of it.
pub(super) fn on_ref(
    git: &Git,
    name: &str,
    repo: &RepoName,
    id: u64,
    session: &SessionId,
    commit: &CommitOid,
) -> Result<bool> {
    let Some(tip) = git.read_ref(name)? else {
        return Ok(false);
    };
    match git.is_ancestor(commit, &tip) {
        Ok(true) => return Ok(true),
        Err(e) if e.code != Code::NoSuchCommit => return Err(e),
        _ => {}
    }
    let copy = git.landed_copy(id, repo, session, commit, &tip)?;
    Ok(copy.is_some())
}
