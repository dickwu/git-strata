//! Holding a run to its plan: every pinned fact is read again, and the first
//! one that moved refuses the run before anything is written.

use std::collections::BTreeSet;
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_deps::PublishChain;
use strata_types::{
    BaseGen, Code, CommitOid, ConfirmToken, PlanLanded, PlanRepo, PlanSibling, PublishPlan,
    RepoName, SessionId, StrataError, serde_rfc3339,
};

use super::{PREPARE, PREPARE_GROUP, Scan, group, landed, locked, prepare, source};
use crate::check::remove_staged_layout;
use crate::message::{Chosen, Messages};
use crate::push::{self, Published};
use crate::siblings::Prepared;
use crate::stage::Staged;
use crate::{Ctx, Result, gate};

/// `detail.reason` of a target that moved, and of every other difference.
const TARGET_MOVED: &str = "plan_target_moved";
const EXPIRED: &str = "plan_expired";

/// One call that executes a plan.
pub struct Run<'a> {
    pub plan: &'a PublishPlan,
    /// The repos of the plan that a run has made its commit in by now.
    pub done: &'a BTreeSet<RepoName>,
    /// Those of them whose commit was dropped since: a new plan has them again.
    pub dropped: &'a BTreeSet<RepoName>,
    pub scan: Scan<'a>,
}

/// The detail of a refusal that says what moved since the plan was made.
pub fn refusal(e: &StrataError) -> Option<&Value> {
    let detail = e.detail.as_ref()?;
    let reason = detail.get("reason")?.as_str()?;
    [TARGET_MOVED, EXPIRED].contains(&reason).then_some(detail)
}

/// Whether `ctx.repo` can run now, before anyone is asked to confirm: every
/// check [`publish`] makes ahead of staging, under the same locks. A repo with
/// only landed selectors is checked for the commits that hold them, and for new
/// content under them.
pub fn verify(ctx: &Ctx, run: &Run) -> Result<()> {
    run.unexpired(ctx)?;
    let sessions = run.sessions(ctx.repo);
    let Some(pinned) = run.plan.repo(ctx.repo) else {
        return locked(ctx, &sessions, || {
            push::fetch_target(ctx)?;
            run.landed(ctx)?;
            run.sources(ctx)
        });
    };
    run.rules(ctx, pinned)?;
    if run.done.contains(ctx.repo) && pinned.validation.is_some() {
        ctx.locks.with_repo(ctx.repo, &mut || {
            push::fetch_target(ctx)?;
            run.delivered_tree(ctx, pinned)
        })??;
        let prep = run.supplied(ctx, layout_session(pinned)?)?;
        return run.siblings(ctx, pinned, &prep);
    }
    crate::reconcile::before_publish(ctx);
    let own = own_sessions(pinned);
    locked(ctx, &sessions, || {
        push::refuse_open(ctx, &own, None, false)?;
        push::fetch_target(ctx)?;
        let (chain, base) = push::target(ctx)?;
        run.target(ctx, pinned, &chain, &base)?;
        run.sources(ctx)
    })?;
    let prep = run.supplied(ctx, layout_session(pinned)?)?;
    run.siblings(ctx, pinned, &prep)
}

/// What [`verify`] would refuse, told from what is here: nothing is fetched,
/// locked or built, and one finding does not hide the next. A fresh answer
/// only a run can give.
pub fn inspect(ctx: &Ctx, run: &Run) -> Vec<StrataError> {
    if let Err(e) = run.unexpired(ctx) {
        return vec![e];
    }
    let mut found = Vec::new();
    if let Some(pinned) = run.plan.repo(ctx.repo) {
        let target = if run.done.contains(ctx.repo) && pinned.validation.is_some() {
            run.delivered_tree(ctx, pinned)
        } else {
            found.push(run.sources(ctx));
            push::target(ctx).and_then(|(chain, base)| run.target(ctx, pinned, &chain, &base))
        };
        let siblings = local_tips(ctx, pinned).and_then(|prep| run.siblings(ctx, pinned, &prep));
        found.extend([run.rules(ctx, pinned), target, siblings]);
    } else {
        found.extend([run.sources(ctx), run.landed(ctx)]);
    }
    found.into_iter().filter_map(Result::err).collect()
}

/// The main tips of the check siblings by the local refs. What deps a base
/// that nobody built would get is not known, so the planned ones stand in.
fn local_tips(ctx: &Ctx, pinned: &PlanRepo) -> Result<Prepared> {
    let mut prep = Prepared::default();
    for planned in &pinned.siblings {
        let (cfg, git) = ctx.sessions.repo_handles(&planned.repo)?;
        if let Some(head) = strata_deps::main_tip(cfg, git)? {
            let tree = git.tree_of(&head)?;
            let base = BaseGen {
                tree,
                ..planned.base.clone()
            };
            prep.ready.insert(planned.repo.clone(), base);
        }
    }
    Ok(prep)
}

/// Commit `ctx.repo`'s candidate and push it when the repo pushes: the same
/// steps, checks and confirmation as any publish, held to the plan. The run
/// claims the repo first and writes down every step; what it could not finish
/// is settled as far as git proves it.
pub fn publish(
    ctx: &Ctx,
    run: &Run,
    confirm: Option<ConfirmToken>,
    shown: Option<Option<CommitOid>>,
) -> Result<Published> {
    let group = run.pinned(ctx)?.group();
    let published =
        push::publish_with(ctx, &group, confirm, shown, &Messages::default(), Some(run));
    super::recover_now(ctx);
    published
}

fn own_sessions(pinned: &PlanRepo) -> BTreeSet<SessionId> {
    pinned.batches.iter().map(|b| b.session.clone()).collect()
}

/// The session whose bases the checks see beside the repo: the smallest id.
fn layout_session(pinned: &PlanRepo) -> Result<&SessionId> {
    let sessions = pinned.batches.iter().map(|b| &b.session);
    sessions.min().ok_or_else(|| {
        let message = format!("a plan of {} without a batch", pinned.repo);
        StrataError::new(Code::Corrupt, message)
    })
}

impl Run<'_> {
    pub(crate) fn combined(&self, repo: &RepoName) -> bool {
        self.plan.repo(repo).is_some_and(|r| r.validation.is_some())
    }

    fn pinned(&self, ctx: &Ctx) -> Result<&PlanRepo> {
        self.plan.repo(ctx.repo).ok_or_else(|| {
            let message = format!(
                "plan {} has nothing to publish in {}",
                self.plan.id, ctx.repo
            );
            let detail = json!({ "reason": "not_in_plan", "plan": self.plan.id, "repo": ctx.repo });
            StrataError::new(Code::InvalidInput, message).with_detail(detail)
        })
    }

    /// Every session with a selector in `repo`, ascending.
    pub(crate) fn sessions(&self, repo: &RepoName) -> Vec<SessionId> {
        let pinned = self.plan.repo(repo).map(own_sessions).unwrap_or_default();
        let landed = self.plan.landed.iter().filter(|l| l.repo == *repo);
        let all: BTreeSet<SessionId> = landed.map(|l| l.session.clone()).chain(pinned).collect();
        all.into_iter().collect()
    }

    /// The checks ahead of staging, under the locks of the run. `base` is what
    /// the commit would stand on now.
    pub(crate) fn hold(
        &self,
        ctx: &Ctx,
        chain: &PublishChain,
        base: &CommitOid,
        prep: &Prepared,
    ) -> Result<()> {
        let pinned = self.pinned(ctx)?;
        self.unexpired(ctx)?;
        self.rules(ctx, pinned)?;
        self.target(ctx, pinned, chain, base)?;
        self.sources(ctx)?;
        self.siblings(ctx, pinned, prep)
    }

    /// The staged tree is the candidate; if it is not, its layout goes.
    pub(crate) fn hold_candidate(&self, ctx: &Ctx, staged: &Staged) -> Result<()> {
        let planned = &self.pinned(ctx)?.tree;
        if staged.tree == *planned {
            return Ok(());
        }
        remove_staged_layout(&staged.worktree)?;
        let message = format!(
            "staging {} again gave another tree than the reviewed one",
            ctx.repo
        );
        let extra = json!({ "planned": planned, "now": staged.tree });
        Err(self.expired(ctx, "candidate_mismatch", message, extra))
    }

    /// The reviewed message; nothing is chosen again.
    pub(crate) fn message(&self, ctx: &Ctx) -> Result<Chosen> {
        Ok(Chosen::from(&self.pinned(ctx)?.message))
    }

    fn unexpired(&self, ctx: &Ctx) -> Result<()> {
        if SystemTime::now() < self.plan.expires {
            return Ok(());
        }
        let expires = serde_rfc3339::format(&self.plan.expires).unwrap_or_default();
        let message = format!("plan {} expired at {expires}", self.plan.id);
        Err(self.expired(ctx, "ttl", message, json!({ "expires": expires })))
    }

    fn rules(&self, ctx: &Ctx, pinned: &PlanRepo) -> Result<()> {
        let mut now = prepare::rules(ctx, pinned.validation.is_some())?;
        let planned = &pinned.rules;
        // Older plans still execute without seeding. A new plan pins the
        // policy, including the distinction between defaults and opt-out.
        if !planned.contains_key("seed_files") {
            now.remove("seed_files");
        }
        let keys: BTreeSet<&String> = planned.keys().chain(now.keys()).collect();
        let changed = keys.into_iter().filter(|k| planned.get(*k) != now.get(*k));
        let changed: Vec<&str> = changed.map(String::as_str).collect();
        if changed.is_empty() {
            return Ok(());
        }
        let message = format!("settings of {} changed: {}", ctx.repo, changed.join(", "));
        let fields = changed
            .iter()
            .map(|k| json!({ "key": k, "planned": planned.get(*k), "now": now.get(*k) }));
        let extra = json!({ "fields": fields.collect::<Vec<_>>() });
        Err(self.expired(ctx, "config_changed", message, extra))
    }

    /// The commit would stand where the plan says, on content that belongs
    /// there. A push would send no more commits than it would have then: origin
    /// has not lost any.
    fn target(
        &self,
        ctx: &Ctx,
        pinned: &PlanRepo,
        chain: &PublishChain,
        base: &CommitOid,
    ) -> Result<()> {
        let planned = &pinned.target;
        if *base == planned.base && ctx.git.is_ancestor(&planned.origin, &chain.origin)? {
            return gate::check_pinned(ctx, &pinned.batches, base);
        }
        let message = format!(
            "the publish target {} of {} moved",
            planned.branch, ctx.repo
        );
        let extra = json!({
            "branch": planned.branch,
            "planned": planned.base,
            "now": base,
            "planned_origin": planned.origin,
            "now_origin": chain.origin,
        });
        Err(self.refuse(ctx, Code::HeadMoved, TARGET_MOVED, message, extra))
    }

    /// Resuming an interrupted group must not test a consumer against the
    /// old candidate if the repo already delivered has moved or been dropped.
    fn delivered_tree(&self, ctx: &Ctx, pinned: &PlanRepo) -> Result<()> {
        let (_, head) = push::target(ctx)?;
        let now = ctx.git.tree_of(&head)?;
        if now == pinned.tree && !self.dropped.contains(ctx.repo) {
            return Ok(());
        }
        let message = format!(
            "the delivered candidate of {} is no longer the publish tip",
            ctx.repo
        );
        Err(self.expired(
            ctx,
            "group_candidate_moved",
            message,
            json!({
                "planned": pinned.tree, "now": now, "head": head,
            }),
        ))
    }

    /// What had landed in a repo that gets no commit is still there.
    fn landed(&self, ctx: &Ctx) -> Result<()> {
        for l in self.plan.landed.iter().filter(|l| l.repo == *ctx.repo) {
            if landed::landed(ctx, l)? {
                continue;
            }
            let message = format!(
                "commit {} of publish {}, which holds {} of {}, is on neither the publish chain nor origin any more",
                l.commit, l.publish, l.path, l.session
            );
            let extra = json!({
                "session": l.session,
                "publish": l.publish,
                "commit": l.commit,
                "count": 1,
                "paths": [l.path],
            });
            return Err(self.expired(ctx, "landed_commit_gone", message, extra));
        }
        Ok(())
    }

    /// Every session that the plan publishes from still has its workspace.
    pub(super) fn present(&self, ctx: &Ctx) -> Result<()> {
        let own = self.plan.repo(ctx.repo);
        for batch in own.map_or(&[][..], |r| &r.batches) {
            let session = &batch.session;
            if prepare::workspace(ctx, session)?.is_none() {
                let message = format!(
                    "session {session} has no workspace of {} any more",
                    ctx.repo
                );
                let extra = json!({ "session": session });
                return Err(self.expired(ctx, "session_removed", message, extra));
            }
        }
        Ok(())
    }

    /// The workspaces: still there, with the same content in every selected
    /// path and nothing new under a selector.
    fn sources(&self, ctx: &Ctx) -> Result<()> {
        self.present(ctx)?;
        let own = self.plan.repo(ctx.repo);
        let pinned = source::Pinned {
            batches: own.map_or(&[][..], |r| &r.batches),
            landed: &self.plan.landed,
            tree: own.map(|r| &r.tree),
        };
        for session in self.sessions(ctx.repo) {
            self.source(ctx, &session, &pinned)?;
        }
        Ok(())
    }

    fn source(&self, ctx: &Ctx, session: &SessionId, pinned: &source::Pinned) -> Result<()> {
        // A session that is gone holds nothing new; one with a batch is not.
        if prepare::workspace(ctx, session)?.is_none() {
            return Ok(());
        }
        let paths = source::changed(ctx, session, pinned, self.scan)?;
        if paths.is_empty() {
            return Ok(());
        }
        let message = format!(
            "{} selected path(s) of {session}/{} changed",
            paths.len(),
            ctx.repo
        );
        let mut extra = source::listed(&paths);
        extra["session"] = json!(session);
        Err(self.expired(ctx, "source_changed", message, extra))
    }

    pub(crate) fn supplied(&self, ctx: &Ctx, layout: &SessionId) -> Result<Prepared> {
        let pinned = self.pinned(ctx)?;
        if pinned.validation.is_some() {
            return group::supplied(ctx, pinned, layout);
        }
        prepare::supplied(ctx, layout)
    }

    fn siblings(&self, ctx: &Ctx, pinned: &PlanRepo, prep: &Prepared) -> Result<()> {
        let now = if pinned.validation.is_some() {
            group::versions(ctx, pinned, prep)?
        } else {
            prepare::versions(ctx, layout_session(pinned)?, prep)?
        };
        for planned in &pinned.siblings {
            let now = now.iter().find(|s| s.repo == planned.repo);
            if now.is_some_and(|n| n.base == planned.base || self.delivered(n)) {
                continue;
            }
            let message = format!(
                "{}, which the checks of {} read, moved",
                planned.repo, ctx.repo
            );
            let extra = json!({
                "sibling": planned.repo,
                "planned": planned.base,
                "now": now.map(|n| &n.base),
            });
            return Err(self.expired(ctx, "check_sibling_moved", message, extra));
        }
        Ok(())
    }

    /// The one legal advance: the sibling holds the tree this very plan put
    /// there.
    fn delivered(&self, now: &PlanSibling) -> bool {
        let own = self.plan.repo(&now.repo);
        self.done.contains(&now.repo) && own.is_some_and(|r| r.tree == now.base.tree)
    }

    fn expired(&self, ctx: &Ctx, why: &str, message: String, mut extra: Value) -> StrataError {
        extra["why"] = json!(why);
        self.refuse(ctx, Code::Drift, EXPIRED, message, extra)
    }

    fn refuse(
        &self,
        ctx: &Ctx,
        code: Code,
        reason: &str,
        message: String,
        mut detail: Value,
    ) -> StrataError {
        detail["reason"] = json!(reason);
        detail["plan"] = json!(self.plan.id);
        detail["repo"] = json!(ctx.repo);
        detail["fix"] = json!(self.fix());
        let message = if self.done.contains(ctx.repo) {
            format!("{message}. Prepare a new plan for the remaining changes")
        } else {
            format!(
                "{message}. {} was not published. Prepare a new plan",
                ctx.repo
            )
        };
        StrataError::new(code, message).with_detail(detail)
    }

    /// The request again, without the repos that have their commit.
    fn fix(&self) -> String {
        let has = |r: &RepoName| self.done.contains(r) && !self.dropped.contains(r);
        let repos = self.plan.repos.iter();
        let open: Vec<&PlanRepo> = repos.filter(|r| !has(&r.repo)).collect();
        prepare_again(&open, &self.plan.landed)
    }
}

/// The command that asks for a plan of `repos` and `landed` once more.
pub fn prepare_again<'a>(
    repos: &[&'a PlanRepo],
    landed: impl IntoIterator<Item = &'a PlanLanded>,
) -> String {
    let pinned = repos.iter().flat_map(|r| {
        let batches = r.batches.iter();
        batches.flat_map(|b| b.paths.iter().map(|p| (&b.session, &r.repo, p)))
    });
    let landed = landed.into_iter().map(|l| (&l.session, &l.repo, &l.path));
    let selectors: Vec<gate::Selector> = pinned.chain(landed).collect();
    let given = repos.iter().filter(|r| r.message.source == "flag");
    let given = given.filter_map(|r| Some((r.repo.clone(), r.message.text.clone()?)));
    let messages = Messages {
        message: None,
        message_for: given.collect(),
    };
    let verb = if repos.iter().any(|r| r.validation.is_some()) {
        PREPARE_GROUP
    } else {
        PREPARE
    };
    gate::command(verb, &selectors, &messages)
}
