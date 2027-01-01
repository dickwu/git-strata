//! Making a plan: one repo of a publish pinned, its candidate tree built.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use strata_gitio::TreeSide;
use strata_store::Lifecycle;
use strata_types::{
    Batch, Code, PlanBatch, PlanChange, PlanId, PlanLanded, PlanObject, PlanRepo, PlanSibling,
    PlanTarget, ReleaseGroup, RepoPath, SessionId, StrataError, TreeOid, WorkspaceState,
    display_url,
};

use super::{Scan, locked, source};
use crate::message::Messages;
use crate::siblings::{self, Prepared};
use crate::{Ctx, Result, gate, message, push, stage};

/// What to pin for `ctx.repo`.
pub struct Ask<'a> {
    pub id: &'a PlanId,
    /// The request without the selectors whose content had landed.
    pub group: &'a ReleaseGroup,
    /// Those selectors, with the proof of each.
    pub landed: &'a [PlanLanded],
    pub messages: &'a Messages,
    pub scan: Scan<'a>,
}

/// Pin `ctx.repo`'s part of the request and build its candidate tree. Fetches
/// the target and the check siblings; writes no publish row, no commit, no
/// chain or anchor ref, and pushes nothing.
pub fn prepare(ctx: &Ctx, ask: &Ask) -> Result<PlanRepo> {
    prepare_one(ctx, ask, false)
}

/// A group resolves its read-only siblings only once every candidate is
/// known. A participant is never filled from a session base or main.
pub fn prepare_for_group(ctx: &Ctx, ask: &Ask) -> Result<PlanRepo> {
    prepare_one(ctx, ask, true)
}

fn prepare_one(ctx: &Ctx, ask: &Ask, combined: bool) -> Result<PlanRepo> {
    let group = push::own_batches(ctx, ask.group)?;
    ctx.cfg.validate_commands()?;
    let sessions: BTreeSet<SessionId> = group.batches.iter().map(|b| b.session.clone()).collect();
    let queue: Vec<SessionId> = sessions.iter().cloned().collect();
    let prep = (!combined).then(|| supplied(ctx, &queue[0])).transpose()?;
    crate::reconcile::before_publish(ctx);
    locked(ctx, &queue, || {
        push::refuse_open(ctx, &sessions, None, false)?;
        pin(ctx, ask, &group, &queue, prep.as_ref())
    })
}

/// The check siblings of `ctx.repo`, all of them.
pub(super) fn supplied(ctx: &Ctx, layout: &SessionId) -> Result<Prepared> {
    let prep = siblings::prepare(ctx, Some(layout))?;
    if prep.missing.is_empty() {
        return Ok(prep);
    }
    let missing = siblings::missing_error(ctx.repo, Some(layout), &prep.missing);
    Err(missing)
}

fn pin(
    ctx: &Ctx,
    ask: &Ask,
    group: &ReleaseGroup,
    queue: &[SessionId],
    prep: Option<&Prepared>,
) -> Result<PlanRepo> {
    push::fetch_target(ctx)?;
    gate::check_fresh_if_needed(ctx, group, ask.messages)?;
    let (chain, base) = push::target(ctx)?;
    let changes = stage::plan(ctx, group, &base)?;
    let dir = RepoPath::try_from(format!("store/tmp/{}-{}", ask.id, ctx.repo))?;
    let tree = stage::candidate(ctx, &base, &changes, &dir)?;
    let batches: Result<Vec<PlanBatch>> = group.batches.iter().map(|b| batch(ctx, b)).collect();
    let batches = batches?;
    let pinned = source::Pinned {
        batches: &batches,
        landed: ask.landed,
        tree: Some(&tree),
    };
    for session in queue {
        unchanged(ctx, session, &pinned, ask.scan)?;
    }
    Ok(PlanRepo {
        repo: ctx.repo.clone(),
        batches,
        target: PlanTarget {
            branch: ctx.cfg.publish.branch.clone(),
            base,
            base_tree: changes.b_tree.clone(),
            origin: chain.origin,
        },
        diff: diff(ctx, &changes.b_tree, &tree)?,
        tree,
        message: message::choose(ctx, group, ask.messages)?.into(),
        rules: rules(ctx, prep.is_none())?,
        siblings: match prep {
            Some(prep) => versions(ctx, &queue[0], prep)?,
            None => Vec::new(),
        },
        validation: None,
    })
}

/// `session`'s workspace of `ctx.repo`; `None` once it has none, or is gone.
pub(crate) fn workspace(ctx: &Ctx, session: &SessionId) -> Result<Option<WorkspaceState>> {
    let gone = [Lifecycle::Removing, Lifecycle::Removed];
    let record = ctx.store.session(session)?;
    let record = record.filter(|r| !gone.contains(&r.lifecycle));
    Ok(record.and_then(|r| r.manifest.repos.get(ctx.repo).cloned()))
}

fn batch(ctx: &Ctx, b: &Batch) -> Result<PlanBatch> {
    let cp = ctx.store.checkpoint(&b.session, b.checkpoint)?;
    let missing = || StrataError::not_in_session(b.session.as_str(), ctx.repo.as_str());
    let ws = workspace(ctx, &b.session)?.ok_or_else(missing)?;
    Ok(PlanBatch {
        session: b.session.clone(),
        checkpoint: b.checkpoint,
        paths: b.paths.clone(),
        head: ws.head,
        base: ws.base,
        files: source::files(&cp, &b.paths),
    })
}

/// The workspace still holds what the checkpoints say. A write since then
/// would make a plan that no run can take.
fn unchanged(ctx: &Ctx, session: &SessionId, pinned: &source::Pinned, scan: Scan) -> Result<()> {
    let paths = source::changed(ctx, session, pinned, scan)?;
    if paths.is_empty() {
        return Ok(());
    }
    let message = format!(
        "files of {session}/{} changed while the plan was made; nothing was recorded, run the command again",
        ctx.repo
    );
    let mut detail = source::listed(&paths);
    detail["reason"] = json!("workspace_changing");
    detail["session"] = json!(session);
    detail["repo"] = json!(ctx.repo);
    Err(StrataError::new(Code::Busy, message).with_detail(detail))
}

fn object(side: TreeSide) -> PlanObject {
    let TreeSide { mode, oid } = side;
    PlanObject { mode, oid }
}

fn diff(ctx: &Ctx, base: &TreeOid, tree: &TreeOid) -> Result<Vec<PlanChange>> {
    let changes = ctx.git.tree_changes(base, tree)?.into_iter();
    let changes = changes.map(|c| PlanChange {
        path: c.path,
        old: c.old.map(object),
        new: c.new.map(object),
    });
    Ok(changes.collect())
}

/// The settings that decide what a run of `ctx.repo` does, by config key.
/// `push_url` is origin's, without credentials: a new token is no new target.
pub(super) fn rules(ctx: &Ctx, combined: bool) -> Result<BTreeMap<String, Value>> {
    let c = ctx.cfg;
    let mut rules = vec![
        ("default_branch", json!(c.default_branch)),
        ("publish.branch", json!(c.publish.branch)),
        ("publish.push", json!(c.publish.push)),
        ("publish.confirm", json!(c.needs_human_confirm())),
        ("checks", json!(c.checks)),
        ("check_siblings", json!(c.check_siblings)),
        ("install", json!(c.install)),
        ("install_inputs", json!(c.install_inputs)),
        ("deps_dirs", json!(c.deps_dirs)),
    ];
    if !c.checks.is_empty() || (combined && !c.group_checks.is_empty()) {
        // null selects the default candidates, [] explicitly disables them.
        // Absence denotes a plan prepared before checks received seeds.
        rules.push(("seed_files", json!(c.seed_files)));
    }
    if !c.file_groups.is_empty() {
        rules.push(("file_groups", json!(c.file_groups)));
    }
    if combined {
        // An older executor also compares rules. It must refuse a group
        // plan even if it ignores the new optional evidence in the store.
        rules.push(("validate_group", json!(true)));
        rules.push(("group_checks", json!(c.group_checks)));
    }
    if c.publish.push {
        let url = ctx.git.push_url("origin")?;
        rules.push(("push_url", json!(display_url(&url))));
    }
    let rules = rules.into_iter().map(|(k, v)| (k.to_owned(), v));
    Ok(rules.collect())
}

/// The version of every repo the checks read: the layout session's own base
/// where it has the repo, else the main tip `prep` holds.
pub(super) fn versions(ctx: &Ctx, layout: &SessionId, prep: &Prepared) -> Result<Vec<PlanSibling>> {
    if !siblings::needed(ctx.cfg) {
        return Ok(Vec::new());
    }
    let record = ctx.store.session(layout)?;
    let own = record.map(|r| r.manifest.repos).unwrap_or_default();
    let names: BTreeSet<_> = ctx.cfg.check_siblings.iter().collect();
    let found = names.into_iter().filter_map(|repo| {
        let pinned = own.get(repo).map(|ws| ws.base.clone());
        Some(PlanSibling {
            repo: repo.clone(),
            session: pinned.is_some().then(|| layout.clone()),
            base: pinned.or_else(|| prep.ready.get(repo).cloned())?,
        })
    });
    Ok(found.collect())
}
