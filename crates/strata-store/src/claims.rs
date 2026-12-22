//! The claims of strict publish plans (store.md, "Schema v10"): which publish
//! runs, or last ran, one repo of a plan, and how far it got.
//!
//! There is one claim per `(plan, repo)`, taken in the commit that records the
//! publish, so a repo cannot be started twice whatever asks for it. Steps only
//! move on; the triggers keep a delivered commit what it is.

use std::time::SystemTime;

use serde_json::json;
use strata_types::{
    Code, PlanId, PlanRepoResult, PlanStep, PlanSteps, ReleaseGroup, RepoName, StrataError,
};

use crate::codec::{
    int, ns, opt_parse, parse, plan_step_of, plan_step_text, publish_phase_of, seq, time,
};
use crate::errors::{NOT_WRITTEN, err, invalid, sql, sql_read};
use crate::plans::V10;
use crate::records::{check_publish, insert_publish};
use crate::rm_state::user_version;
use crate::sql::{Connection, Params, SqlResult, params};
use crate::txn::Tx;
use crate::{PublishPhase, Result, Store};

/// A claim with a step that git or the remote can see and that has no end:
/// [`PlanRepoResult::unsettled`] in SQL.
pub(crate) const UNSETTLED: &str = "(commit_state = 'running' OR ref_state IN ('running', 'unknown') \
     OR push_state IN ('running', 'unknown'))";

fn w(op: &'static str) -> impl Fn(crate::sql::Error) -> StrataError + Copy {
    move |e| sql(e, op, NOT_WRITTEN)
}

struct Row {
    plan: String,
    repo: String,
    publish: i64,
    attempts: i64,
    /// commit, ref, push, rebase, auto-close
    steps: [String; 5],
    commit: Option<String>,
    replaced: Option<String>,
    push_message: Option<String>,
    claimed: i64,
    updated: i64,
}

fn result(row: Row) -> Result<PlanRepoResult> {
    let [commit, chain, push, rebase, auto_close] = row.steps;
    Ok(PlanRepoResult {
        plan: parse(row.plan, "plan id")?,
        repo: parse(row.repo, "repo")?,
        publish: seq(row.publish, "publish id")?,
        attempts: seq(row.attempts, "attempts")?,
        steps: PlanSteps {
            commit: plan_step_of(&commit)?,
            chain: plan_step_of(&chain)?,
            push: plan_step_of(&push)?,
            rebase: plan_step_of(&rebase)?,
            auto_close: plan_step_of(&auto_close)?,
        },
        commit: opt_parse(row.commit, "commit")?,
        replaced: opt_parse(row.replaced, "commit")?,
        push_message: row.push_message,
        claimed: time(row.claimed),
        updated: time(row.updated),
    })
}

/// The claims `cond` picks, by plan and repo; none before schema v10.
fn results(c: &Connection, cond: &str, args: impl Params) -> Result<Vec<PlanRepoResult>> {
    if user_version(c)? < V10 {
        return Ok(Vec::new());
    }
    let q = format!(
        "SELECT plan, repo, publish, attempts, commit_state, ref_state, push_state, rebase_state, \
                auto_close_state, commit_oid, replaced, push_message, claimed_ns, updated_ns \
         FROM publish_plan_claims WHERE {cond} ORDER BY plan, repo"
    );
    let rows: Vec<Row> = c
        .prepare(&q)
        .map_err(sql_read)?
        .query_map(args, |r| {
            Ok(Row {
                plan: r.get(0)?,
                repo: r.get(1)?,
                publish: r.get(2)?,
                attempts: r.get(3)?,
                steps: [r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?],
                commit: r.get(9)?,
                replaced: r.get(10)?,
                push_message: r.get(11)?,
                claimed: r.get(12)?,
                updated: r.get(13)?,
            })
        })
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    rows.into_iter().map(result).collect()
}

/// A repo is free when no run has claimed it, or when the last one has ended
/// and put nothing on the chain.
fn refuse_taken(c: &Connection, last: &PlanRepoResult) -> Result<()> {
    let phase: String = c
        .query_row(
            "SELECT phase FROM publishes WHERE id = ?1",
            [int(last.publish, "publish")?],
            |r| r.get(0),
        )
        .map_err(sql_read)?;
    let ended = publish_phase_of(&phase)? == PublishPhase::Done;
    if ended && last.steps.chain == PlanStep::NotStarted {
        return Ok(());
    }
    let PlanRepoResult {
        plan,
        repo,
        publish,
        ..
    } = last;
    Err(err(
        Code::Busy,
        format!("publish {publish} has claimed {repo} of plan {plan}"),
        json!({ "reason": "plan_claimed", "plan": plan, "repo": repo, "publish": publish }),
    ))
}

/// The one repo of `group`.
fn repo_of(group: &ReleaseGroup) -> Result<&RepoName> {
    let mut repos = group.batches.iter().map(|b| &b.repo);
    let first = repos.next();
    first
        .filter(|first| repos.all(|r| r == *first))
        .ok_or_else(|| invalid("repos", "a claim is for one repo"))
}

/// Write `next`, for a repo that has no claim yet or in place of its claim.
fn put(c: &Connection, op: &'static str, next: &PlanRepoResult, first: bool) -> Result<()> {
    let q = if first {
        "INSERT INTO publish_plan_claims (plan, repo, publish, attempts, commit_state, ref_state, push_state, \
             rebase_state, auto_close_state, commit_oid, replaced, push_message, claimed_ns, updated_ns) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
    } else {
        "UPDATE publish_plan_claims SET publish = ?3, attempts = ?4, commit_state = ?5, ref_state = ?6, \
             push_state = ?7, rebase_state = ?8, auto_close_state = ?9, commit_oid = ?10, replaced = ?11, \
             push_message = ?12, claimed_ns = ?13, updated_ns = ?14 WHERE plan = ?1 AND repo = ?2"
    };
    let steps = next.steps;
    c.execute(
        q,
        params![
            next.plan.as_str(),
            next.repo.as_str(),
            int(next.publish, "publish")?,
            int(next.attempts, "attempts")?,
            plan_step_text(steps.commit),
            plan_step_text(steps.chain),
            plan_step_text(steps.push),
            plan_step_text(steps.rebase),
            plan_step_text(steps.auto_close),
            next.commit.as_ref().map(|c| c.as_str()),
            next.replaced.as_ref().map(|c| c.as_str()),
            next.push_message.as_deref(),
            ns(next.claimed, "claimed")?,
            ns(next.updated, "updated")?
        ],
    )
    .map_err(w(op))?;
    Ok(())
}

impl Store {
    /// Record the publish of one repo of `plan` and claim the repo for it, in
    /// one commit. `push`: whether the run ends with a push. A repo whose
    /// claim is still open, or that has its commit, is `Busy`
    /// (`plan_claimed`), and nothing is recorded.
    pub fn claim_plan_repo(
        &self,
        plan: &PlanId,
        group: &ReleaseGroup,
        message: Option<&str>,
        push: bool,
        at: SystemTime,
    ) -> Result<u64> {
        const OP: &str = "claim_plan_repo";
        check_publish(group, message)?;
        let repo = repo_of(group)?;
        let started = ns(at, "at")?;
        self.write(OP, |c| {
            let last = of_repo(c, plan, repo)?;
            if let Some(last) = &last {
                refuse_taken(c, last)?;
            }
            let publish = insert_publish(c, OP, group, message, started)?;
            let claim = PlanRepoResult {
                plan: plan.clone(),
                repo: repo.clone(),
                publish,
                attempts: last.as_ref().map_or(1, |l| l.attempts + 1),
                steps: PlanSteps {
                    commit: PlanStep::Running,
                    chain: PlanStep::NotStarted,
                    push: match push {
                        true => PlanStep::NotStarted,
                        false => PlanStep::NotRequested,
                    },
                    rebase: PlanStep::NotStarted,
                    auto_close: PlanStep::NotStarted,
                },
                commit: None,
                replaced: None,
                push_message: None,
                claimed: at,
                updated: at,
            };
            put(c, OP, &claim, last.is_none())?;
            Ok(Tx::Commit(publish))
        })
    }

    /// Write `next` over `was`. `false`: the claim is no longer what `was`
    /// says, and nothing is written.
    pub fn replace_plan_result(&self, was: &PlanRepoResult, next: &PlanRepoResult) -> Result<bool> {
        const OP: &str = "replace_plan_result";
        let run = |r: &PlanRepoResult| (r.plan.clone(), r.repo.clone(), r.publish, r.attempts);
        if run(was) != run(next) {
            return Err(invalid("claim", "a result stays with its run"));
        }
        self.write(OP, |c| {
            if of_repo(c, &was.plan, &was.repo)?.as_ref() != Some(was) {
                return Ok(Tx::Rollback(false));
            }
            put(c, OP, next, false)?;
            Ok(Tx::Commit(true))
        })
    }

    /// One entry for every repo of `plan` that a run has claimed, by name.
    pub fn plan_results(&self, plan: &PlanId) -> Result<Vec<PlanRepoResult>> {
        self.read(|c| results(c, "plan = ?1", [plan.as_str()]))
    }

    /// The claims of `repo` that a look at git can still move on: something of
    /// them has no end, a commit is not at the remote yet, or the publish row
    /// is open.
    pub fn open_plan_results(&self, repo: &RepoName) -> Result<Vec<PlanRepoResult>> {
        let cond = format!(
            "repo = ?1 AND ({UNSETTLED} OR (ref_state = 'done' AND push_state IN ('not_started', 'rejected')) \
             OR EXISTS (SELECT 1 FROM publishes p WHERE p.id = publish_plan_claims.publish AND p.phase = 'unknown'))"
        );
        self.read(|c| results(c, &cond, [repo.as_str()]))
    }
}

fn of_repo(c: &Connection, plan: &PlanId, repo: &RepoName) -> Result<Option<PlanRepoResult>> {
    let found = results(
        c,
        "plan = ?1 AND repo = ?2",
        params![plan.as_str(), repo.as_str()],
    )?;
    Ok(found.into_iter().next())
}
