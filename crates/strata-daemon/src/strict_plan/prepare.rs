//! `publish_prepare`: what `publish` would do with a group, pinned for a later
//! `publish_execute`.

use std::collections::BTreeSet;
use std::time::SystemTime;

use serde::Deserialize;
use serde_json::{Value, json};
use strata_publish::gate;
use strata_publish::message::Messages;
use strata_publish::strict::{self, Ask};
use strata_store::PublishRecord;
use strata_types::{
    Batch, Code, CommitOid, PlanFile, PlanLanded, PublishPlan, ReleaseGroup, RepoName, RepoPath,
    RunId, SessionId, StrataError,
};

use super::{progress, show};
use crate::handlers::{
    Server, group_sources, landed_before, never_sent, one_entry, refresh_refused, rerun_paths,
    writing,
};
use crate::startup::Core;
use crate::{PLAN_KEEP, Result};

/// Pin every repo of `group` that gets a commit, or none. Nothing is committed
/// or pushed, and no publish row is written.
pub(crate) fn prepare(
    srv: &Server<'_, '_>,
    group: &ReleaseGroup,
    messages: &Messages,
    validate_group: bool,
    memory_run: Option<&RunId>,
) -> Result<Value> {
    let core = srv.core();
    if group.batches.is_empty() {
        let message = "the release group has no batch";
        return Err(StrataError::new(Code::InvalidInput, message));
    }
    messages.validate(group)?;
    let id = strata_session::random_plan_id();
    let rows = core.store.publishes_for_sources(&group_sources(group))?;
    let (open, mut landed) = split(srv, &rows, group)?;
    let names: BTreeSet<RepoName> = open.batches.iter().map(|b| b.repo.clone()).collect();
    let mut kept = messages.clone();
    kept.message_for.retain(|repo, _| names.contains(repo));
    let scan = |s: &SessionId, r: &RepoName| srv.trackers().scan(s, r);
    let catalog = core.snapshot()?;
    let mut repos = Vec::new();
    for repo in &names {
        let ask = Ask {
            id: &id,
            group: &open,
            landed: &landed,
            messages: &kept,
            scan: &scan,
        };
        writing();
        let prepare = if validate_group {
            strict::prepare_for_group
        } else {
            strict::prepare
        };
        match srv.with_plan_ctx(catalog, repo, |ctx| prepare(ctx, &ask)) {
            Ok(pinned) => repos.push(pinned),
            Err(e) => {
                let (proofs, all) = match e.code {
                    Code::NoCommit => on_the_chain(srv, &rows, &open, repo)?,
                    _ => (Vec::new(), false),
                };
                landed.extend(proofs);
                if !all {
                    let e = gate::with_prepare_command(e, group, messages, validate_group);
                    let unsent = unsent_in(core, &landed, repo);
                    return Err(srv.decorate_publish_error(e, repo, Vec::new(), unsent));
                }
            }
        }
    }
    let created = SystemTime::now();
    let mut plan = PublishPlan {
        id,
        created,
        expires: created + PLAN_KEEP,
        repos,
        landed,
    };
    if validate_group && let Some(first) = plan.repos.first() {
        let repo = first.repo.clone();
        srv.with_plan_ctx(catalog, &repo, |ctx| {
            strict::group::validate(ctx, &mut plan)
        })
        .map_err(|e| srv.decorate_publish_error(e, &repo, Vec::new(), Vec::new()))?;
    }
    let mut result = record(core, &plan)?;
    if !plan.repos.is_empty()
        && let Some(run) = memory_run
    {
        core.memory.observe(catalog, run, &plan);
    }
    if validate_group && plan.repos.is_empty() {
        result["group_validation"] = json!({"repos": [], "rollout_order":"not_applicable"});
    }
    Ok(result)
}

/// Store the finished `plan` and reply with it.
fn record(core: &Core, plan: &PublishPlan) -> Result<Value> {
    let progress = progress::of(core, plan, false)?;
    if plan.repos.is_empty() {
        // Nothing to run, so nothing to keep.
        let mut v = show::document(core, plan, &progress, false, Value::Null);
        for key in ["plan_id", "created", "expires"] {
            v[key] = Value::Null;
        }
        return Ok(v);
    }
    core.store.record_plan(plan)?;
    let valid = json!({ "ok": true, "problems": [] });
    Ok(show::document(core, plan, &progress, false, valid))
}

/// `group` without the selectors whose content has landed, and those with their
/// proofs. One whose proof has left the chain is open: the gate or staging says
/// what is wrong with it.
fn split(
    srv: &Server<'_, '_>,
    rows: &[PublishRecord],
    group: &ReleaseGroup,
) -> Result<(ReleaseGroup, Vec<PlanLanded>)> {
    let core = srv.core();
    let (mut open, mut landed) = (Vec::new(), Vec::new());
    for b in &group.batches {
        let (_, proofs) = rerun_paths(core, rows, b)?;
        let mut paths = b.paths.clone();
        for (path, proof) in proofs {
            let l = proven(core, b, path, Vec::new(), proof)?;
            if holds(srv, &l)? {
                paths.retain(|p| *p != l.path);
                landed.push(l);
            }
        }
        // Only a batch that landed whole is left out, not one that came empty.
        if !paths.is_empty() || b.paths.is_empty() {
            open.push(Batch { paths, ..b.clone() });
        }
    }
    let open = ReleaseGroup {
        id: group.id,
        batches: open,
    };
    Ok((open, landed))
}

/// After a `NoCommit`: the target holds all that `repo`'s batches would commit.
/// It has landed when earlier publishes of the same sessions put it there, as
/// for `publish` (review H4); the workspaces may still show it as their own.
/// The proofs of that, and whether they cover all of it.
fn on_the_chain(
    srv: &Server<'_, '_>,
    rows: &[PublishRecord],
    open: &ReleaseGroup,
    repo: &RepoName,
) -> Result<(Vec<PlanLanded>, bool)> {
    let core = srv.core();
    let (mut landed, mut all) = (Vec::new(), true);
    for b in open.batches.iter().filter(|b| b.repo == *repo) {
        let Some(proof) = landed_before(rows, b) else {
            all = false;
            continue;
        };
        let cp = core.store.checkpoint(&b.session, b.checkpoint)?;
        for path in &b.paths {
            let files = strict::files(&cp, std::slice::from_ref(path));
            let l = proven(core, b, path.clone(), files, proof.clone())?;
            match holds(srv, &l)? {
                true => landed.push(l),
                false => all = false,
            }
        }
    }
    Ok((landed, all))
}

/// For a refusal in `repo`: the entry of a commit that has some of what was asked
/// for and was never sent. Nothing else would name it.
fn unsent_in(core: &Core, landed: &[PlanLanded], repo: &RepoName) -> Vec<Value> {
    let own = landed.iter().filter(|l| l.repo == *repo);
    let entry = one_entry(own.map(|l| progress::landed(core, l)));
    entry.filter(never_sent).into_iter().collect()
}

/// The rule that every run of the plan applies to its proofs again.
fn holds(srv: &Server<'_, '_>, l: &PlanLanded) -> Result<bool> {
    srv.with_publish_ctx(&l.repo, |ctx| strict::landed(ctx, l))
}

/// What a plan keeps of an `already_published` entry.
#[derive(Deserialize)]
struct Proof {
    publish: u64,
    commit: CommitOid,
    push: Value,
}

fn proven(
    core: &Core,
    b: &Batch,
    path: RepoPath,
    files: Vec<PlanFile>,
    entry: Value,
) -> Result<PlanLanded> {
    let entry = refresh_refused(core, b, entry);
    let proof: Proof = serde_json::from_value(entry)
        .map_err(|e| StrataError::new(Code::Corrupt, format!("a publish row's outcome: {e}")))?;
    Ok(PlanLanded {
        repo: b.repo.clone(),
        session: b.session.clone(),
        checkpoint: b.checkpoint,
        path,
        files,
        publish: proof.publish,
        commit: proof.commit,
        push: proof.push,
    })
}
