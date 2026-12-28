//! The plan as `publish_prepare` and `publish_status` reply it.

use std::time::SystemTime;

use serde_json::{Value, json};
use strata_publish::strict::{self, Run};
use strata_types::{
    PlanId, PlanRepo, PublishPlan, RepoName, SessionId, StrataError, serde_rfc3339,
};

use super::load;
use super::progress::{self, Progress, State};
use crate::Result;
use crate::confirm_flow::needs_confirm;
use crate::handlers::{Server, json_of};
use crate::startup::Core;

/// How many entries of `diff` and `files` a reply has; the totals are exact.
const LISTED: usize = 200;

/// `publish_status`: the plan, how far it got, and whether the rest could run by
/// what is known here. Fetches nothing, waits for nobody and writes nothing.
pub(crate) fn status(srv: &Server<'_, '_>, id: &PlanId) -> Result<Value> {
    let core = srv.core();
    let plan = load(core, id)?;
    let (progress, running) = now(core, &plan)?;
    let validity = match running {
        true => Value::Null,
        false => validity(srv, &plan, &progress),
    };
    Ok(document(core, &plan, &progress, running, validity))
}

/// How far the plan got, and whether a run of it is going on.
fn now(core: &Core, plan: &PublishPlan) -> Result<(Progress, bool)> {
    let running = || core.running_plans.holds(&plan.id);
    if !running() {
        let progress = progress::of(core, plan, false)?;
        if !running() {
            return Ok((progress, false));
        }
        // A run began while the claims were read.
    }
    Ok((progress::of(core, plan, true)?, true))
}

/// The stored plan (types.md, "Publish plans") under `plan_id`, with what has
/// become of it.
pub(super) fn document(
    core: &Core,
    plan: &PublishPlan,
    progress: &Progress,
    running: bool,
    validity: Value,
) -> Value {
    let repos = plan.repos.iter().map(|r| repo(core, r, &progress[&r.repo]));
    let entries = progress::all_landed(core, plan);
    let landed = plan.landed.iter().zip(entries).map(|(l, mut v)| {
        v["session"] = json!(l.session);
        v["checkpoint"] = json!(l.checkpoint);
        v["path"] = json!(l.path);
        v
    });
    let mut data = json!({
        "plan_id": plan.id,
        "state": state(progress, running),
        "created": serde_rfc3339::format(&plan.created).ok(),
        "expires": serde_rfc3339::format(&plan.expires).ok(),
        "validity": validity,
        "repos": repos.collect::<Vec<_>>(),
        "landed": landed.collect::<Vec<_>>(),
    });
    if let Some(report) = strict::group::report(plan) {
        data["group_validation"] = report;
    }
    data
}

/// How far the whole plan got. Whether the rest can still run is `validity`.
pub(super) fn state(progress: &Progress, running: bool) -> &'static str {
    use State::{Committed, NotStarted, Pushed, Unknown};
    let states = || progress.values().map(|p| p.state);
    if running {
        "running"
    } else if states().any(|s| s == Unknown) {
        "unknown"
    } else if states().all(|s| matches!(s, Committed | Pushed)) {
        "done"
    } else if states().all(|s| s == NotStarted) {
        "not_started"
    } else {
        "partial"
    }
}

fn repo(core: &Core, pinned: &PlanRepo, progress: &progress::RepoProgress) -> Value {
    let mut v = json_of(pinned);
    v.as_object_mut().expect("plan repo").remove("validation");
    cut(&mut v, "diff");
    for batch in v["batches"].as_array_mut().into_iter().flatten() {
        cut(batch, "files");
    }
    let siblings = v.as_object_mut().and_then(|v| v.remove("siblings"));
    v["checks"] = json!({ "commands": pinned.rules.get("checks"), "siblings": siblings });
    let flags = core.pinned(&pinned.repo);
    v["confirm"] = json!(flags.is_ok_and(|f| f.push && needs_confirm(&f)));
    v["execution"] = progress.execution.clone();
    v
}

/// The first entries of `v[key]`, and how many there are.
fn cut(v: &mut Value, key: &str) {
    if let Some(list) = v[key].as_array_mut() {
        let total = list.len();
        list.truncate(LISTED);
        v[format!("{key}_total")] = json!(total);
    }
}

/// `{ok, problems}`: whether a run could start what is left, each problem the
/// refusal it would get. `null` once nothing is left, and while an outcome is
/// not known.
fn validity(srv: &Server<'_, '_>, plan: &PublishPlan, progress: &Progress) -> Value {
    let open = progress::open(plan, progress);
    if open.is_empty() || progress.values().any(|p| p.state == State::Unknown) {
        return Value::Null;
    }
    let problems = problems(srv, plan, progress);
    let problems: Vec<Value> = problems.iter().map(problem).collect();
    json!({ "ok": problems.is_empty(), "problems": problems })
}

/// Why the repos that are left could not run, by what is here.
pub(super) fn problems(
    srv: &Server<'_, '_>,
    plan: &PublishPlan,
    progress: &Progress,
) -> Vec<(RepoName, StrataError)> {
    let open = progress::open(plan, progress);
    let (done, dropped) = (progress::done(progress), progress::dropped(progress));
    let scan = |s: &SessionId, r: &RepoName| srv.trackers().look(s, r);
    let run = Run {
        plan,
        done: &done,
        dropped: &dropped,
        scan: &scan,
    };
    let mut check = progress::to_check(plan, &open);
    if SystemTime::now() >= plan.expires {
        // The same for every repo.
        check.truncate(1);
    }
    let problems = check.into_iter().flat_map(|repo| {
        let found = srv.with_publish_ctx(repo, |ctx| Ok(strict::inspect(ctx, &run)));
        let found = found.unwrap_or_else(|e| vec![e]);
        found.into_iter().map(|e| (repo.clone(), e))
    });
    problems.collect()
}

fn problem((repo, e): &(RepoName, StrataError)) -> Value {
    let mut v = json_of(e);
    v["repo"] = json!(repo);
    v
}
