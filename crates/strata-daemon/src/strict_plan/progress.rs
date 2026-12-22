//! What became of each repo of a plan, by the publish rows its runs closed
//! (`outcome.plan`).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};
use strata_store::{PublishPhase, PublishRecord};
use strata_types::{PlanRepo, PublishPlan, RepoName};

use crate::Result;
use crate::handlers::{group_sources, refresh_refused};
use crate::startup::Core;

/// How far the runs got in one repo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    NotStarted,
    /// The commit is on the local chain, and the repo does not push.
    Committed,
    Pushed,
    /// The commit is on the local chain; the remote refused it.
    Rejected,
    /// A run ended without an answer: what it did is not known.
    Unknown,
}

pub(super) struct RepoProgress {
    pub state: State,
    /// What the last run left, as an `already_published` entry; null before one.
    pub entry: Value,
}

impl RepoProgress {
    /// It has its commit, so no run starts it again.
    pub fn is_done(&self) -> bool {
        use State::{Committed, Pushed, Rejected};
        matches!(self.state, Committed | Pushed | Rejected)
    }
}

/// One entry for every repo of the plan.
pub(super) type Progress = BTreeMap<RepoName, RepoProgress>;

pub(super) fn of(core: &Core, plan: &PublishPlan) -> Result<Progress> {
    let sources = group_sources(&plan.request());
    let rows = core.store.publishes_for_sources(&sources)?;
    let repos = plan.repos.iter();
    let repos = repos.map(|r| (r.repo.clone(), of_repo(core, plan, r, &rows)));
    Ok(repos.collect())
}

fn of_repo(
    core: &Core,
    plan: &PublishPlan,
    pinned: &PlanRepo,
    rows: &[PublishRecord],
) -> RepoProgress {
    let own = rows.iter().rev().filter_map(|row| {
        let o = row.outcome.as_ref()?;
        (o["plan"] == json!(plan.id) && o["repo"] == json!(pinned.repo)).then_some((row, o))
    });
    let started = |(row, o): &(&PublishRecord, &Value)| {
        row.phase == PublishPhase::Unknown || o["commit"].is_string()
    };
    let Some((row, o)) = own.into_iter().find(started) else {
        return RepoProgress {
            state: State::NotStarted,
            entry: Value::Null,
        };
    };
    let entry = json!({
        "repo": pinned.repo,
        "publish": row.group.id,
        "commit": o["commit"],
        "message_source": o["message_source"],
        "push": o["push"],
    });
    if row.phase == PublishPhase::Unknown {
        let state = State::Unknown;
        return RepoProgress { state, entry };
    }
    let entry = match pinned.group().batches.first() {
        Some(batch) => refresh_refused(core, batch, entry),
        None => entry,
    };
    let state = match entry["push"]["kind"].as_str() {
        None => State::Committed,
        Some("Pushed") => State::Pushed,
        Some("Refused") => State::Rejected,
        Some(_) => State::Unknown,
    };
    RepoProgress { state, entry }
}

pub(super) fn done(progress: &Progress) -> BTreeSet<RepoName> {
    let done = progress.iter().filter(|(_, p)| p.is_done());
    done.map(|(repo, _)| repo.clone()).collect()
}

/// The repos no run has started yet, in the plan's order.
pub(super) fn open<'p>(plan: &'p PublishPlan, progress: &Progress) -> Vec<&'p RepoName> {
    let names = plan.repos.iter().map(|r| &r.repo);
    names
        .filter(|repo| progress[*repo].state == State::NotStarted)
        .collect()
}

/// What must hold before any of `open` starts: those repos, and the ones where
/// everything asked for had landed when the plan was made.
pub(super) fn to_check<'p>(plan: &'p PublishPlan, open: &[&'p RepoName]) -> Vec<&'p RepoName> {
    if open.is_empty() {
        return Vec::new();
    }
    let landed = plan.landed.iter().map(|l| &l.repo);
    let landed: BTreeSet<&RepoName> = landed.filter(|r| plan.repo(r).is_none()).collect();
    open.iter().copied().chain(landed).collect()
}
