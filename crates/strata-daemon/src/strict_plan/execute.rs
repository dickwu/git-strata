//! `publish_execute`: deliver what is left of a plan, repo by repo in its order.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use strata_publish::Published;
use strata_publish::strict::{self, Run};
use strata_types::{
    Code, PlanId, PlanLanded, PlanStep, PublishPlan, RepoName, SessionId, StrataError,
};

use super::progress::{self, Progress, State};
use super::{load, show, status_command};
use crate::Result;
use crate::auto_close::{self, PublishCall};
use crate::handlers::{Server, published_json, writing};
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
            let state = progress::of(core, &plan, false).map(|p| show::state(&p, false));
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
    let baselines = auto_close::baselines(core, &plan.sessions());
    let progress = settled(srv, plan)?;
    let (mut done, dropped) = (progress::done(&progress), progress::dropped(&progress));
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
            dropped: &dropped,
            scan: &scan,
        };
        let checked = srv.with_verify_ctx(repo, |ctx| strict::verify(ctx, &run));
        checked.map_err(|e| failed(e, repo, Vec::new()))?;
    }
    if let Some(first) = open.first()
        && plan.repos.iter().any(|r| r.validation.is_some())
    {
        writing();
        srv.with_verify_ctx(first, |ctx| strict::group::recheck(ctx, plan, &done))
            .map_err(|e| failed(e, first, Vec::new()))?;
    }
    let mut published = Vec::new();
    for repo in open {
        let run = Run {
            plan,
            done: &done,
            dropped: &dropped,
            scan: &scan,
        };
        match deliver(srv, &run, repo) {
            Ok(p) => published.push(published_json(repo, &p)),
            Err(e) => return Err(failed(e, repo, published)),
        }
        done.insert(repo.clone());
    }
    progress::note_close(core, plan, |_| PlanStep::Running);
    let mut data = srv.published_reply(&PublishCall {
        group: &plan.request(),
        baselines: &baselines,
        published: &published,
        already: &already,
    });
    let sessions = &data["auto_close"]["sessions"];
    progress::note_close(core, plan, |repo| progress::closed(repo, sessions));
    data["plan_id"] = json!(plan.id);
    data["state"] = json!(show::state(&progress::of(core, plan, false)?, false));
    Ok(data)
}

fn deliver(srv: &Server<'_, '_>, run: &Run, repo: &RepoName) -> Result<Published> {
    let token = srv.confirm_push(repo)?;
    writing();
    srv.with_publish_ctx(repo, |ctx| strict::publish(ctx, run, token, None))
}

/// How far the plan got. What an earlier run left without an end is settled
/// first, from git, the ref audit and origin; while that proves nothing, or
/// origin could not be asked, nothing of the plan runs.
fn settled(srv: &Server<'_, '_>, plan: &PublishPlan) -> Result<Progress> {
    let core = srv.core();
    let progress = progress::of(core, plan, false)?;
    let unknown = |p: &Progress| {
        let all = p.iter().filter(|(_, p)| p.state == State::Unknown);
        all.map(|(repo, _)| repo.clone()).collect::<Vec<_>>()
    };
    let untold = unknown(&progress);
    if untold.is_empty() {
        return Ok(progress);
    }
    let settle = |repo: &RepoName| {
        writing();
        let settled = srv.with_publish_ctx(repo, |ctx| strict::settle(ctx, plan));
        settled.map_err(|e| {
            srv.decorate_publish_error(e, repo, Vec::new(), already(core, plan, &progress))
        })
    };
    untold.iter().try_for_each(settle)?;
    let progress = progress::of(core, plan, false)?;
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
/// that was asked for had landed before. The newest commit stands for such a
/// repo: a push sends all that is below it, so no other can be missing at origin
/// while that one is there.
fn already(core: &Core, plan: &PublishPlan, progress: &Progress) -> Vec<Value> {
    let done = plan.repos.iter().map(|r| &progress[&r.repo]);
    let done = done.filter(|p| p.is_done()).map(|p| p.entry.clone());
    let mut newest: BTreeMap<&RepoName, &PlanLanded> = BTreeMap::new();
    for l in plan.landed.iter().filter(|l| plan.repo(&l.repo).is_none()) {
        let held = newest.entry(&l.repo).or_insert(l);
        if held.publish < l.publish {
            *held = l;
        }
    }
    let landed = newest.into_values().map(|l| {
        let row = core.store.publish_record(l.publish).ok().flatten();
        progress::or_dropped(core, plan, &l.repo, row.as_ref(), progress::landed(core, l))
    });
    done.chain(landed).collect()
}
