//! `publish_execute`: deliver what is left of a plan, repo by repo in its order.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use strata_publish::Published;
use strata_publish::strict::{self, Run};
use strata_types::{
    Batch, Code, PlanId, PlanLanded, PublishPlan, RepoName, SessionId, StrataError,
};

use super::progress::{self, Progress, State};
use super::{load, show, status_command};
use crate::Result;
use crate::auto_close::{self, PublishCall};
use crate::handlers::{Server, published_json, refresh_refused, writing};
use crate::startup::Core;

/// A refusal names the plan and how far it is, as a success does.
pub(crate) fn execute(srv: &Server<'_, '_>, id: &PlanId) -> Result<Value> {
    let core = srv.core();
    let plan = load(core, id)?;
    let _running = core.running_plans.begin(id)?;
    run(srv, &plan).map_err(|mut e| {
        let detail = e.detail.get_or_insert_with(|| json!({}));
        if let Some(detail) = detail.as_object_mut() {
            detail.insert("plan".into(), json!(id));
            let state = progress::of(core, &plan).map(|p| show::state(&p, false));
            detail.insert("plan_state".into(), json!(state.ok()));
        }
        e
    })
}

/// Everything that can refuse the run does so before a human is asked and
/// before the first commit. A repo that has its commit is reported and left
/// alone: a refused push is never sent again from here.
fn run(srv: &Server<'_, '_>, plan: &PublishPlan) -> Result<Value> {
    let core = srv.core();
    let request = plan.request();
    let sessions: BTreeSet<SessionId> = request.batches.iter().map(|b| b.session.clone()).collect();
    let baselines = auto_close::baselines(core, &sessions);
    let progress = settled(srv, plan)?;
    let mut done = progress::done(&progress);
    let already = already(core, plan, &progress);
    let open = progress::open(plan, &progress);
    let scan = |s: &SessionId, r: &RepoName| srv.trackers().scan(s, r);
    let failed = |e: StrataError, repo: &RepoName, published: Vec<Value>| {
        srv.decorate_publish_error(e, repo, published, already.clone())
    };
    for repo in progress::to_check(plan, &open) {
        let run = Run {
            plan,
            done: &done,
            scan: &scan,
        };
        let checked = srv.with_publish_ctx(repo, |ctx| strict::verify(ctx, &run));
        checked.map_err(|e| failed(e, repo, Vec::new()))?;
    }
    let mut published = Vec::new();
    for repo in open {
        let run = Run {
            plan,
            done: &done,
            scan: &scan,
        };
        match deliver(srv, &run, repo) {
            Ok(p) => published.push(published_json(repo, &p)),
            Err(e) => return Err(failed(e, repo, published)),
        }
        done.insert(repo.clone());
    }
    let mut data = srv.published_reply(&PublishCall {
        group: &request,
        baselines: &baselines,
        published: &published,
        already: &already,
    });
    data["plan_id"] = json!(plan.id);
    data["state"] = json!(show::state(&progress::of(core, plan)?, false));
    Ok(data)
}

fn deliver(srv: &Server<'_, '_>, run: &Run, repo: &RepoName) -> Result<Published> {
    let token = srv.confirm_push(repo)?;
    writing();
    let r = srv.with_publish_ctx(repo, |ctx| strict::publish(ctx, run, token, None));
    srv.core().sync_unknown_publish_warnings();
    r
}

/// How far the plan got. A repo whose outcome nobody knows is looked up at
/// origin first; while that proves nothing, nothing of the plan runs.
fn settled(srv: &Server<'_, '_>, plan: &PublishPlan) -> Result<Progress> {
    let core = srv.core();
    let progress = progress::of(core, plan)?;
    let unknown = |p: &Progress| {
        let all = p.iter().filter(|(_, p)| p.state == State::Unknown);
        all.map(|(repo, _)| repo.clone()).collect::<Vec<_>>()
    };
    let open = unknown(&progress);
    if open.is_empty() {
        return Ok(progress);
    }
    for repo in &open {
        writing();
        srv.with_publish_ctx(repo, |ctx| {
            strict::settle(ctx);
            Ok(())
        })?;
    }
    core.sync_unknown_publish_warnings();
    let progress = progress::of(core, plan)?;
    let Some(repo) = unknown(&progress).into_iter().next() else {
        return Ok(progress);
    };
    let entry = &progress[&repo].entry;
    let message = format!(
        "what plan {} did in {repo} is not known yet; nothing was started, and nothing is run again",
        plan.id
    );
    let detail = json!({
        "reason": "plan_unknown",
        "publish": entry["publish"],
        "commit": entry["commit"],
        "push": entry["push"],
        "fix": status_command(&plan.id),
    });
    let e = StrataError::new(Code::Unknown, message).with_detail(detail);
    Err(srv.decorate_publish_error(e, &repo, Vec::new(), already(core, plan, &progress)))
}

/// `already_published`: every repo that has its commit, and the ones where all
/// that was asked for had landed before.
fn already(core: &Core, plan: &PublishPlan, progress: &Progress) -> Vec<Value> {
    let done = plan.repos.iter().map(|r| &progress[&r.repo]);
    let done = done.filter(|p| p.is_done()).map(|p| p.entry.clone());
    let mut seen = BTreeSet::new();
    let landed = plan.landed.iter();
    let landed = landed.filter(|l| plan.repo(&l.repo).is_none() && seen.insert(&l.repo));
    done.chain(landed.map(|l| landed_json(core, l))).collect()
}

fn landed_json(core: &Core, l: &PlanLanded) -> Value {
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
    refresh_refused(core, &batch, entry)
}
