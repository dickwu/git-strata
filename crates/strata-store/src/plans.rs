//! Strict publish plans (store.md, "Schema v10"): what `publish --prepare`
//! pinned, written once and never changed.
//!
//! The rows hold no reference to a session or a checkpoint: a plan does not
//! keep either alive, and one whose session is gone can no longer be run.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_types::{
    Code, CommitOid, PlanBatch, PlanChange, PlanId, PlanMessage, PlanRepo, PlanSibling, PlanTarget,
    PlanValidation, PublishPlan, StrataError,
};

use crate::claims::UNSETTLED;
use crate::codec::{from_json, ns, parse, time, to_json};
use crate::errors::{NOT_WRITTEN, err, invalid_field, sql, sql_read};
use crate::records::check_batches;
use crate::rm_state::user_version;
use crate::sql::{Connection, Params, SqlResult, params};
use crate::txn::Tx;
use crate::{Result, Store};

/// The schema version that has the plan tables.
pub(crate) const V10: i64 = 10;

fn w(op: &'static str) -> impl Fn(crate::sql::Error) -> StrataError + Copy {
    move |e| sql(e, op, NOT_WRITTEN)
}

/// `InvalidInput`, reason `no_such_plan`.
pub fn no_such_plan(id: &PlanId) -> StrataError {
    err(
        Code::InvalidInput,
        format!("no such publish plan: {id}"),
        json!({ "reason": "no_such_plan", "plan": id }),
    )
}

/// `publish_plan_repos.detail`: what has no column of its own.
#[derive(Serialize, Deserialize)]
struct Detail {
    batches: Vec<PlanBatch>,
    origin: CommitOid,
    diff: Vec<PlanChange>,
    message: PlanMessage,
    rules: BTreeMap<String, Value>,
    #[serde(default)]
    siblings: Vec<PlanSibling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    validation: Option<PlanValidation>,
}

struct RepoRow {
    repo: String,
    branch: String,
    base: String,
    base_tree: String,
    tree: String,
    detail: String,
}

fn plan_repo(row: RepoRow) -> Result<PlanRepo> {
    let detail: Detail = from_json(&row.detail, "publish_plan_repos.detail")?;
    Ok(PlanRepo {
        repo: parse(row.repo, "repo")?,
        batches: detail.batches,
        target: PlanTarget {
            branch: row.branch,
            base: parse(row.base, "commit")?,
            base_tree: parse(row.base_tree, "tree")?,
            origin: detail.origin,
        },
        tree: parse(row.tree, "tree")?,
        diff: detail.diff,
        message: detail.message,
        rules: detail.rules,
        siblings: detail.siblings,
        validation: detail.validation,
    })
}

fn load_repos(c: &Connection, id: &str) -> Result<Vec<PlanRepo>> {
    let q = "SELECT repo, branch, base, base_tree, tree, detail FROM publish_plan_repos \
             WHERE plan = ?1 ORDER BY seq";
    let rows: Vec<RepoRow> = c
        .prepare(q)
        .map_err(sql_read)?
        .query_map([id], |r| {
            Ok(RepoRow {
                repo: r.get(0)?,
                branch: r.get(1)?,
                base: r.get(2)?,
                base_tree: r.get(3)?,
                tree: r.get(4)?,
                detail: r.get(5)?,
            })
        })
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    rows.into_iter().map(plan_repo).collect()
}

/// The plans `cond` picks, newest first; none before schema v10.
fn load(c: &Connection, cond: &str, args: impl Params) -> Result<Vec<PublishPlan>> {
    if user_version(c)? < V10 {
        return Ok(Vec::new());
    }
    let q = format!(
        "SELECT id, created_ns, expires_ns, landed FROM publish_plans WHERE {cond} \
         ORDER BY created_ns DESC, id"
    );
    let heads: Vec<(String, i64, i64, String)> = c
        .prepare(&q)
        .map_err(sql_read)?
        .query_map(args, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    heads
        .into_iter()
        .map(|(id, created, expires, landed)| {
            let repos = load_repos(c, &id)?;
            Ok(PublishPlan {
                id: parse(id, "plan id")?,
                created: time(created),
                expires: time(expires),
                repos,
                landed: from_json(&landed, "publish_plans.landed")?,
            })
        })
        .collect()
}

/// Plans that ended before `cutoff` (none before schema v10), without those
/// that have an unsettled claim: it is what is left to find out from.
pub(crate) fn expired_before(c: &Connection, cutoff: i64) -> Result<Vec<String>> {
    if user_version(c)? < V10 {
        return Ok(Vec::new());
    }
    let q = format!(
        "SELECT id FROM publish_plans WHERE expires_ns < ?1 \
         AND id NOT IN (SELECT plan FROM publish_plan_claims WHERE {UNSETTLED}) ORDER BY id"
    );
    c.prepare(&q)
        .map_err(sql_read)?
        .query_map([cutoff], |r| r.get(0))
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)
}

/// One plan's rows, under the gc gate. The count of plans deleted.
pub(crate) fn delete(c: &Connection, id: &str) -> SqlResult<usize> {
    c.execute("DELETE FROM publish_plan_claims WHERE plan = ?1", [id])?;
    c.execute("DELETE FROM publish_plan_repos WHERE plan = ?1", [id])?;
    c.execute("DELETE FROM publish_plans WHERE id = ?1", [id])
}

fn insert_repo(c: &Connection, id: &PlanId, seq: usize, r: &PlanRepo) -> Result<()> {
    const OP: &str = "record_plan";
    let detail = Detail {
        batches: r.batches.clone(),
        origin: r.target.origin.clone(),
        diff: r.diff.clone(),
        message: r.message.clone(),
        rules: r.rules.clone(),
        siblings: r.siblings.clone(),
        validation: r.validation.clone(),
    };
    c.execute(
        "INSERT INTO publish_plan_repos (plan, seq, repo, branch, base, base_tree, tree, detail) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id.as_str(),
            seq as i64,
            r.repo.as_str(),
            r.target.branch.as_str(),
            r.target.base.as_str(),
            r.target.base_tree.as_str(),
            r.tree.as_str(),
            to_json(&detail, "detail")?
        ],
    )
    .map_err(w(OP))?;
    Ok(())
}

impl Store {
    /// Keep a prepared plan, all of its repos in one commit. Every session it
    /// names must still exist and hold the checkpoints it was made from.
    pub fn record_plan(&self, plan: &PublishPlan) -> Result<()> {
        const OP: &str = "record_plan";
        let (created, expires) = (ns(plan.created, "created")?, ns(plan.expires, "expires")?);
        if expires <= created {
            return Err(invalid_field(
                "expires",
                "a plan must expire after it is created",
            ));
        }
        if plan.repos.is_empty() {
            return Err(invalid_field("repos", "a plan needs at least one repo"));
        }
        let request = plan.request();
        self.write(OP, |c| {
            check_batches(c, OP, &request.batches)?;
            c.execute(
                "INSERT INTO publish_plans (id, created_ns, expires_ns, landed) VALUES (?1, ?2, ?3, ?4)",
                params![plan.id.as_str(), created, expires, to_json(&plan.landed, "landed")?],
            )
            .map_err(w(OP))?;
            for (seq, r) in plan.repos.iter().enumerate() {
                insert_repo(c, &plan.id, seq, r)?;
            }
            Ok(Tx::Commit(()))
        })
    }

    pub fn publish_plan(&self, id: &PlanId) -> Result<Option<PublishPlan>> {
        self.read(|c| Ok(load(c, "id = ?1", [id.as_str()])?.pop()))
    }

    /// The plans that may still be run at `now`, and older ones with a claim
    /// that nobody has settled, newest first.
    pub fn live_plans(&self, now: SystemTime) -> Result<Vec<PublishPlan>> {
        let now = ns(now, "now")?;
        let cond = format!(
            "expires_ns > ?1 OR id IN (SELECT plan FROM publish_plan_claims WHERE {UNSETTLED})"
        );
        self.read(|c| load(c, &cond, [now]))
    }
}
