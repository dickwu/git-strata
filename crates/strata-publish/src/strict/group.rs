//! Check one final combination before recording a plan, and again before
//! execution starts. The plan holds evidence, never a confirmation token.

mod layout;
mod pins;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use strata_types::{Code, PlanValidation, PublishPlan, RepoName, RepoPath, StrataError};

use crate::push::err_json;
use crate::{Ctx, Result, check, stage};
use layout::Evidence;

pub(crate) use pins::{supplied, versions};

/// Every participant must already have its final tree. A refusal leaves no
/// executable plan. Sibling fetches take only the sibling's own lock.
pub fn validate(ctx: &Ctx, plan: &mut PublishPlan) -> Result<()> {
    pins::pin(ctx, plan)?;
    let mut verified = preflight(ctx, plan, &BTreeSet::new())?;
    for part in &mut plan.repos {
        part.validation = verified.remove(&part.repo);
    }
    Ok(())
}

/// Run after the normal plan verification and before confirmation or claims.
/// Even a resumed run sees the original trees. Do not replay checks of repos
/// already delivered.
pub fn recheck(ctx: &Ctx, plan: &PublishPlan, done: &BTreeSet<RepoName>) -> Result<()> {
    if plan.repos.iter().any(|r| r.validation.is_none()) {
        return Err(StrataError::new(
            Code::Corrupt,
            "incomplete group validation evidence",
        ));
    }
    preflight(ctx, plan, done).map(|_| ())
}

/// Supply the same inputs to the normal, mandatory per-repo publish checks.
pub(crate) fn check_staged(
    ctx: &Ctx,
    plan: &PublishPlan,
    staged: &stage::Staged,
) -> Result<check::ChecksRan> {
    let root = staged.layout_root();
    let (_, inputs) = layout::place(ctx, plan, root, Some(ctx.repo))?;
    check::run_commands(ctx.cfg, &ctx.cfg.checks, &staged.worktree, || {
        inputs.verify(ctx, root)
    })
}

fn at_repo(mut error: StrataError, name: &RepoName) -> StrataError {
    let detail = error.detail.get_or_insert_with(|| json!({}));
    detail["repo"] = json!(name);
    error
}

fn preflight(ctx: &Ctx, plan: &PublishPlan, done: &BTreeSet<RepoName>) -> Result<Evidence> {
    let root = &ctx.deps.paths.root;
    let rel = RepoPath::try_from(format!(
        "store/tmp/{}+group",
        strata_session::random_plan_id()
    ))?;
    stage::refuse_symlinks(root, &rel)?;
    strata_apfs::mkdir_rooted(root, &rel, 0o700, false)?;
    let dir = root.join(rel.as_str());
    let mut rows = sources(plan);
    let checked = (|| {
        let (mut evidence, inputs) = layout::place(ctx, plan, &dir, None)?;
        for (name, sealed) in &evidence {
            let row = rows.get_mut(name).expect("candidate");
            row["deps"] = json!(sealed.deps);
            row["inputs_hash"] = json!(sealed.inputs_hash);
        }
        for part in &plan.repos {
            let name = &part.repo;
            let row = rows.get_mut(name).expect("candidate");
            if done.contains(name) {
                row["status"] = json!("already_delivered");
                continue;
            }
            let (cfg, _) = ctx.sessions.repo_handles(name)?;
            cfg.validate_commands()?;
            let checked = evidence.get_mut(name).expect("placed candidate");
            let cwd = dir.join(name.as_str());
            for (kind, commands, count) in [
                ("checks", &cfg.checks, &mut checked.checks_ran),
                (
                    "group_checks",
                    &cfg.group_checks,
                    &mut checked.group_checks_ran,
                ),
            ] {
                if commands.is_empty() {
                    continue;
                }
                let result = check::run_commands(cfg, commands, &cwd, || inputs.verify(ctx, &dir));
                match result {
                    Ok(ran) => *count = ran.ran,
                    Err(e) => {
                        let mut error = at_repo(e, name);
                        let detail = error.detail.as_mut().expect("repo");
                        detail["check_kind"] = json!(kind);
                        row[format!("{kind}_ran")] = detail["checks_ran"].clone();
                        return Err(error);
                    }
                }
                row[format!("{kind}_ran")] = json!(*count);
            }
            passed(row, checked);
        }
        Ok(evidence)
    })();
    if let Err(mut cleanup) = stage::remove_layout(root, &rel) {
        if let Err(e) = checked {
            cleanup.detail.get_or_insert_with(|| json!({}))["cause"] = err_json(&e);
        }
        return Err(cleanup);
    }
    checked.map_err(|mut e| {
        let detail = e.detail.get_or_insert_with(|| json!({}));
        for (name, row) in &mut rows {
            if detail["repo"] == name.as_str() {
                row["status"] = json!("failed");
            }
        }
        detail["group_validation"] = document(plan, rows);
        e
    })
}

type Rows = BTreeMap<RepoName, Value>;

fn sources(plan: &PublishPlan) -> Rows {
    let mut rows = Rows::new();
    for part in &plan.repos {
        rows.insert(
            part.repo.clone(),
            json!({
                "repo":part.repo, "source":"candidate", "tree":part.tree,
                "status":"not_run", "checks_ran":0, "group_checks_ran":0,
            }),
        );
    }
    for (name, pin) in pins::read_only(plan) {
        let source = if pin.session.is_some() {
            "session_pin"
        } else {
            "main_tip"
        };
        rows.insert(
            name.clone(),
            json!({
                "repo":name, "source":source, "session":pin.session,
                "tree":pin.base.tree, "deps":pin.base.deps,
                "status":"read_only", "checks_ran":0, "group_checks_ran":0,
            }),
        );
    }
    rows
}

fn passed(row: &mut Value, checked: &PlanValidation) {
    let status = if checked.checks_ran == 0 && checked.group_checks_ran == 0 {
        "not_configured"
    } else {
        "passed"
    };
    row["status"] = json!(status);
    row["deps"] = json!(checked.deps);
    row["inputs_hash"] = json!(checked.inputs_hash);
    row["checks_ran"] = json!(checked.checks_ran);
    row["group_checks_ran"] = json!(checked.group_checks_ran);
}

fn document(plan: &PublishPlan, rows: Rows) -> Value {
    let rollout = if plan.repos.len() > 1 {
        "unverified"
    } else {
        "not_applicable"
    };
    json!({"repos":rows.into_values().collect::<Vec<_>>(), "rollout_order":rollout})
}

/// Preparation and status show the same evidence, independently of the
/// execution status. A normal plan has no such field.
pub fn report(plan: &PublishPlan) -> Option<Value> {
    plan.repos.first()?.validation.as_ref()?;
    let mut rows = sources(plan);
    for part in &plan.repos {
        passed(rows.get_mut(&part.repo)?, part.validation.as_ref()?);
    }
    Some(document(plan, rows))
}
