//! Refuse a parked base before staging or asking for confirmation.
use crate::{Ctx, Result};
use serde_json::json;
use strata_types::{
    Code, CommitOid, PlanBatch, ReleaseGroup, RepoName, RepoPath, SessionId, StrataError,
};

/// What one `--from` names.
pub(crate) type Selector<'a> = (&'a SessionId, &'a RepoName, &'a RepoPath);

/// Why a fork is never a source of a publish: its workspaces hold what its
/// parent had not published, and a commit would carry that out with it.
pub const NO_PUBLISH: &str =
    "it holds unpublished work of that session, so nothing is published from it";

pub fn rerun_command(group: &ReleaseGroup) -> String {
    command("git-strata publish", &selectors(group), &Default::default())
}

fn selectors(group: &ReleaseGroup) -> Vec<Selector<'_>> {
    let batches = group.batches.iter();
    batches
        .flat_map(|b| b.paths.iter().map(move |p| (&b.session, &b.repo, p)))
        .collect()
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `verb` with `selectors` and the messages that apply to their repos.
pub(crate) fn command(
    verb: &str,
    selectors: &[Selector],
    messages: &crate::message::Messages,
) -> String {
    let mut cmd = String::from(verb);
    for (session, repo, path) in selectors {
        let from = quote(&format!("{session}:{repo}:{path}"));
        cmd.push_str(&format!(" --from {from}"));
    }
    if let Some(message) = &messages.message {
        cmd.push_str(&format!(" -m {}", quote(message)));
    }
    for (repo, message) in &messages.message_for {
        if selectors.iter().any(|(_, r, _)| *r == repo) {
            let text = quote(&format!("{repo}={message}"));
            cmd.push_str(&format!(" --message-for {text}"));
        }
    }
    cmd
}

pub fn check_with_messages(
    ctx: &Ctx,
    group: &ReleaseGroup,
    b: &CommitOid,
    messages: &crate::message::Messages,
) -> Result<()> {
    check(ctx, group, b).map_err(|e| with_rerun_command(e, group, messages))
}

/// Rebind a per-repo refusal to the complete request at the RPC boundary.
pub fn with_rerun_command(
    e: StrataError,
    group: &ReleaseGroup,
    messages: &crate::message::Messages,
) -> StrataError {
    with_command(e, "git-strata publish", group, messages)
}

/// [`with_rerun_command`] for `publish --prepare`.
pub fn with_prepare_command(
    e: StrataError,
    group: &ReleaseGroup,
    messages: &crate::message::Messages,
    validate_group: bool,
) -> StrataError {
    let verb = if validate_group {
        crate::strict::PREPARE_GROUP
    } else {
        crate::strict::PREPARE
    };
    with_command(e, verb, group, messages)
}

fn with_command(
    mut e: StrataError,
    verb: &str,
    group: &ReleaseGroup,
    messages: &crate::message::Messages,
) -> StrataError {
    if let Some(detail) = &mut e.detail
        && detail["reason"] == "baseline_moved"
    {
        detail["fix"] = json!(command(verb, &selectors(group), messages));
    }
    e
}

/// Check the local ref snapshot; this never writes.
pub fn check_cached(
    ctx: &Ctx,
    group: &ReleaseGroup,
    messages: &crate::message::Messages,
) -> Result<()> {
    let b = crate::merge_base(ctx.git, ctx.cfg)?;
    check_with_messages(ctx, group, &b, messages)
}

/// A missing target or a rejected cached ancestry needs a fresh cache before
/// handing a refusal to the human. Baseline moves require new checkpoints.
pub fn needs_refresh(error: &StrataError) -> bool {
    error.code == Code::NoSuchBranch
        || error.detail.as_ref().and_then(|d| d["reason"].as_str()) == Some("base_not_on_main")
}

/// Caller holds the repo lock. Fill Git's object and private remote-ref caches;
/// no publish/anchor refs, workspaces, or SQLite rows change here.
pub fn refresh_refs(ctx: &Ctx) -> Result<()> {
    ctx.git.fetch("origin", &ctx.cfg.default_branch)?;
    if ctx.cfg.publish.branch != ctx.cfg.default_branch {
        ctx.git.fetch("origin", &ctx.cfg.publish.branch)?;
    }
    Ok(())
}

/// The execution preflight already owns the repo lock.
pub fn check_fresh_if_needed(
    ctx: &Ctx,
    group: &ReleaseGroup,
    messages: &crate::message::Messages,
) -> Result<()> {
    match check_cached(ctx, group, messages) {
        Err(e) if needs_refresh(&e) => {
            refresh_refs(ctx)?;
            check_cached(ctx, group, messages)
        }
        result => result,
    }
}

/// Publish holds the repo lock. The read-only plan uses an optimistic
/// local snapshot; publish rechecks after fetch before staging exists.
pub fn check(ctx: &Ctx, group: &ReleaseGroup, b: &CommitOid) -> Result<()> {
    let main = main_tip(ctx)?;
    for batch in group.batches.iter().filter(|batch| &batch.repo == ctx.repo) {
        ctx.store.refuse_fork(&batch.session, NO_PUBLISH)?;
        let session = ctx.store.session(&batch.session)?.ok_or_else(|| {
            StrataError::new(Code::NoSuchSession, format!("no session {}", batch.session))
        })?;
        let ws = session.manifest.repos.get(ctx.repo).ok_or_else(|| {
            StrataError::new(Code::NoSuchRepo, format!("no workspace {}", ctx.repo))
        })?;
        let cp = ctx.store.checkpoint(&batch.session, batch.checkpoint)?;
        if cp.base.tree != ctx.git.tree_of(&ws.head)? {
            return Err(StrataError::new(
                Code::HeadMoved,
                "the workspace baseline moved after the publish checkpoint; rerun this publish",
            )
            .with_detail(
                json!({"reason":"baseline_moved", "session":batch.session, "repo":ctx.repo,
                    "fix":rerun_command(group)}),
            ));
        }
        on_main(ctx, &batch.session, &ws.head, b, &main)?;
    }
    Ok(())
}

/// [`check`] for the run of a plan. It commits what the checkpoints hold
/// against the bases they were made from, and moves the workspaces onto that
/// commit from wherever they are by now. A session that is gone is passed over:
/// it ends the plan, wherever it stood.
pub(crate) fn check_pinned(ctx: &Ctx, batches: &[PlanBatch], b: &CommitOid) -> Result<()> {
    let main = main_tip(ctx)?;
    for PlanBatch { session, head, .. } in batches {
        let Some(ws) = crate::strict::workspace(ctx, session)? else {
            continue;
        };
        on_main(ctx, session, head, b, &main)?;
        on_main(ctx, session, &ws.head, b, &main)?;
    }
    Ok(())
}

fn main_tip(ctx: &Ctx) -> Result<CommitOid> {
    strata_deps::main_tip(ctx.cfg, ctx.git)?
        .ok_or_else(|| StrataError::new(Code::NoSuchBranch, "main_tip has not been fetched"))
}

/// Whether [`check`] refuses `session`'s workspace for the commit that it is
/// based on.
pub(crate) fn is_off_main(ctx: &Ctx, session: &SessionId) -> Result<bool> {
    let head = crate::rebase::workspace(ctx, session)?.head;
    let b = crate::merge_base(ctx.git, ctx.cfg)?;
    Ok(!has_base(ctx, &head, &b, &main_tip(ctx)?)?)
}

fn has_base(ctx: &Ctx, base: &CommitOid, b: &CommitOid, main: &CommitOid) -> Result<bool> {
    Ok(ctx.git.is_ancestor(base, b)? || ctx.git.is_ancestor(base, main)?)
}

/// `base`, which `session`'s content is a difference from, is part of the
/// publish target `b` or of `main`.
fn on_main(
    ctx: &Ctx,
    session: &SessionId,
    base: &CommitOid,
    b: &CommitOid,
    main: &CommitOid,
) -> Result<()> {
    if has_base(ctx, base, b, main)? {
        return Ok(());
    }
    let commits = ctx.git.history_between(b, base, 21)?;
    let ahead = ctx.git.is_ancestor(main, base)?;
    let scope = crate::pending::Scope::of(ctx);
    let fix = if let Some(fix) = crate::pending::replay_fix(scope, ctx.cfg, session)? {
        fix
    } else if ahead {
        format!(
            "ask the human: if git-strata push {} has unpushed commits, run it first; push {} from the main checkout ({}) to origin/{}, then rerun this publish (after git-strata sync --session {} if origin moved)",
            ctx.repo,
            base,
            ctx.cfg.path.display(),
            ctx.cfg.default_branch,
            session
        )
    } else {
        format!(
            "ask the human: recover the publish chain first; only if that is not possible, approve git-strata sync --session {} --repo {} --accept-diverged, which drops base commits including {}; then rerun this publish",
            session, ctx.repo, base
        )
    };
    Err(StrataError::new(Code::InvalidInput, "the workspace base is on neither the publish target nor main_tip")
        .with_detail(json!({"reason":"base_not_on_main", "session":session, "repo":ctx.repo, "base":base,
            "b":b, "main":main, "base_only":commits.iter().take(20).map(|c| json!({"head":c.oid,"subject":c.subject})).collect::<Vec<_>>(),
            "more":commits.len()>20, "fix":fix})))
}
