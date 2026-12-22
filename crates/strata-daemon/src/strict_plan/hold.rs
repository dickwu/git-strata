//! Which plans keep a session from being closed by the daemon.

use std::time::SystemTime;

use serde_json::{Value, json};
use strata_publish::strict;
use strata_types::{PublishPlan, RepoName, SessionId, StrataError};

use super::progress::{self, State};
use super::show;
use crate::Result;
use crate::handlers::Server;

/// The plans that name `s` and have work left: a run of one is going on, what
/// one did is not known yet, or its next run could still publish something. A
/// plan that cannot run any more has let go of its sessions.
///
/// Read from the claims alone, whoever asks: the close at the end of a run is
/// judged inside that run, when every repo has its commit.
pub(crate) fn pending(srv: &Server<'_, '_>, s: &SessionId) -> Result<Vec<Value>> {
    let core = srv.core();
    let live = core.store.live_plans(SystemTime::now())?;
    // A run that began in time may go on past the end of its plan.
    let going = core.running_plans.ids().into_iter();
    let going = going.filter(|id| live.iter().all(|p| p.id != *id));
    let going = going.filter_map(|id| core.store.publish_plan(&id).transpose());
    let going = going.collect::<Result<Vec<_>>>()?;
    let named = live.iter().chain(&going);
    let named = named.filter(|plan| plan.sessions().contains(s));
    let left = named.filter_map(|plan| work_left(srv, plan).transpose());
    left.collect()
}

/// `{plan, repos, state}`, when something of `plan` is not finished.
fn work_left(srv: &Server<'_, '_>, plan: &PublishPlan) -> Result<Option<Value>> {
    let core = srv.core();
    let progress = progress::of(core, plan, core.running_plans.holds(&plan.id))?;
    let left = |repos: &[&RepoName], state: State| {
        let id = &plan.id;
        json!({ "plan": id, "repos": repos, "state": state })
    };
    for state in [State::Running, State::Unknown] {
        let repos = progress.iter().filter(|(_, p)| p.state == state);
        let repos: Vec<&RepoName> = repos.map(|(repo, _)| repo).collect();
        if !repos.is_empty() {
            return Ok(Some(left(&repos, state)));
        }
    }
    let open = progress::open(plan, &progress);
    // Only a pinned fact that moved ends a plan. What cannot be read right now
    // says nothing about it.
    let over = |(_, e): &(RepoName, StrataError)| strict::refusal(e).is_some();
    if open.is_empty() || show::problems(srv, plan, &progress).iter().any(over) {
        return Ok(None);
    }
    Ok(Some(left(&open, State::NotStarted)))
}
