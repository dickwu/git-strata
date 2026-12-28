//! Strict flow adapter. The daemon owns the plan and publication. The local
//! runner only exports its immutable trees, never a session checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use strata_flow::StrictPublish;
use strata_flow::runner::{Plan, PlanState};
use strata_handoff::{CandidateVersion, RepoVersion, io_error};
use strata_types::{
    BlobId, Code, CommitOid, Config, PlanId, RepoName, RepoPath, SessionId, StrataError, TreeOid,
};

use crate::{Result, confirm, ro};

#[derive(Deserialize)]
struct Document {
    plan_id: Option<PlanId>,
    state: String,
    repos: Vec<Repo>,
    landed: Vec<Landed>,
}

#[derive(Deserialize)]
struct Repo {
    repo: RepoName,
    tree: TreeOid,
    target: Target,
    batches: Vec<Batch>,
    execution: Execution,
}

#[derive(Deserialize)]
struct Target {
    base_tree: TreeOid,
}

#[derive(Deserialize)]
struct Batch {
    session: SessionId,
    paths: Vec<RepoPath>,
}

#[derive(Deserialize)]
struct Landed {
    session: SessionId,
    repo: RepoName,
    path: RepoPath,
}

#[derive(Deserialize)]
struct Execution {
    state: String,
    commit: Option<CommitOid>,
}

fn mismatch() -> StrataError {
    StrataError::new(
        Code::Drift,
        "strict publish plan does not match the requested candidate",
    )
    .with_detail(json!({"reason":"candidate_changed"}))
}

/// Both prepare and status have the same reply shape. A plan id alone is
/// insufficient: compare all the selectors, including those already landed.
pub(super) fn plan(data: &Value, session: &SessionId, request: &StrictPublish) -> Result<Plan> {
    let doc = Document::deserialize(data).map_err(|_| mismatch())?;
    if let Some(e) = data["landed"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(confirm::unpushed)
    {
        return Err(e);
    }
    let id = doc
        .plan_id
        .ok_or_else(|| StrataError::new(Code::NoCommit, "no candidate left to test"))?;
    let state = match doc.state.as_str() {
        "not_started" => PlanState::Ready,
        "partial" => PlanState::Partial,
        "done" => PlanState::Done,
        "running" | "unknown" => {
            return Err(
                StrataError::new(Code::Unknown, "strict plan outcome is not known")
                    .with_detail(json!({"reason":"plan_unknown","plan":id})),
            );
        }
        _ => return Err(mismatch()),
    };
    if state != PlanState::Done && data["validity"]["ok"] != true {
        let problem = serde_json::from_value(data["validity"]["problems"][0].clone()).ok();
        return Err(problem.unwrap_or_else(mismatch));
    }
    let mut repos = BTreeMap::new();
    let mut paths = BTreeSet::new();
    let mut open = 0;
    for row in doc.repos {
        match row.execution.state.as_str() {
            "not_started" => open += 1,
            "committed" | "pushed" if row.execution.commit.is_some() => {}
            _ => return Err(mismatch()),
        }
        for batch in row.batches {
            if &batch.session != session {
                return Err(mismatch());
            }
            for path in batch.paths {
                paths.insert((row.repo.clone(), path));
            }
        }
        let version = RepoVersion {
            tree: row.tree,
            base_tree: row.target.base_tree,
        };
        if repos.insert(row.repo, version).is_some() {
            return Err(mismatch());
        }
    }
    for entry in doc.landed {
        if &entry.session != session {
            return Err(mismatch());
        }
        paths.insert((entry.repo, entry.path));
    }
    let requested = request
        .paths
        .iter()
        .flat_map(|(repo, paths)| paths.iter().map(move |p| (repo.clone(), p.clone())))
        .collect::<BTreeSet<_>>();
    if paths != requested
        || !repos.keys().eq(request.paths.keys())
        || (open == 0) != (state == PlanState::Done)
        || (open == repos.len()) != (state == PlanState::Ready)
    {
        return Err(mismatch());
    }
    Ok(Plan { id, repos, state })
}

pub(super) fn materialize(config: &Config, plan: &Plan, root: &Path) -> Result<BlobId> {
    // The status RPC truncates its path lists. Read the complete pinned diff
    // from the same plan in the read-only store, checking both tree ids.
    let stored = ro::open_store(config)?
        .publish_plan(&plan.id)?
        .ok_or_else(mismatch)?;
    let inputs = root.join("inputs");
    let src = inputs.join("src");
    let base = inputs.join("base");
    for dir in [&inputs, &src, &base, &root.join("out")] {
        DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(io_error)?;
    }
    let mut changes = BTreeMap::new();
    for (repo, version) in &plan.repos {
        let pinned = stored.repo(repo).ok_or_else(mismatch)?;
        if pinned.tree != version.tree || pinned.target.base_tree != version.base_tree {
            return Err(mismatch());
        }
        let rc = config.repos.get(repo).ok_or_else(mismatch)?;
        let git = strata_gitio::Git::open(&rc.path)?;
        git.export_tree(&version.tree, &src.join(repo.as_str()))?;
        git.export_tree(&version.base_tree, &base.join(repo.as_str()))?;
        changes.insert(repo, &pinned.diff);
    }
    let diff = json!({"plan_id":plan.id, "repos":plan.repos, "changes":changes});
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(inputs.join("diff.json"))
        .map_err(io_error)?;
    file.write_all(diff.to_string().as_bytes())
        .map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    strata_overlay::input_fingerprint(&inputs)
}

pub(super) fn verify(root: &Path, version: &CandidateVersion) -> Result<()> {
    for path in [root, &root.join("inputs"), &root.join("out")] {
        if !fs::symlink_metadata(path).map_err(io_error)?.is_dir() {
            return Err(mismatch());
        }
    }
    if strata_overlay::input_fingerprint(&root.join("inputs"))? != version.inputs {
        return Err(mismatch());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Value {
        json!({
            "plan_id":"plan-abcdefgh","state":"not_started",
            "validity":{"ok":true,"problems":[]},
            "repos":[{
                "repo":"hub","tree":"a".repeat(40),"target":{"base_tree":"b".repeat(40)},
                "execution":{"state":"not_started","commit":null},
                "batches":[{"session":"s-abcdefgh","paths":["src"]}]
            }],
            "landed":[{"repo":"hub","session":"s-abcdefgh","path":"doc"}]
        })
    }

    fn parse(data: &Value) -> Result<Plan> {
        let session = SessionId::try_from("s-abcdefgh".to_owned()).unwrap();
        let request =
            serde_json::from_value(json!({"paths":{"hub":["doc","src"]},"tests":["test"]}))
                .unwrap();
        plan(data, &session, &request)
    }

    #[test]
    fn strict_plan_checks_all_selectors_and_uses_only_confirmed_delivery_states() {
        let data = ready();
        assert_eq!(parse(&data).unwrap().state, PlanState::Ready);
        for (path, replacement) in [
            ("/repos/0/batches/0/session", json!("s-ijklmnop")),
            ("/repos/0/batches/0/paths", json!(["other"])),
            ("/landed/0/path", json!("other")),
            ("/landed/0/session", json!("s-ijklmnop")),
            ("/validity", Value::Null),
            ("/state", json!("partial")),
            ("/state", json!("done")),
            ("/repos/0/target/base_tree", json!("short")),
        ] {
            let mut bad = data.clone();
            *bad.pointer_mut(path).unwrap() = replacement;
            assert!(parse(&bad).is_err(), "{path}");
        }
        for state in ["running", "unknown"] {
            let mut uncertain = data.clone();
            uncertain["state"] = json!(state);
            assert_eq!(parse(&uncertain).unwrap_err().code, Code::Unknown);
        }
        let mut done = data;
        done["state"] = json!("done");
        done["validity"] = Value::Null;
        for state in [
            "pushed",
            "committed",
            "rejected",
            "committed_not_pushed",
            "unknown",
        ] {
            done["repos"][0]["execution"] = json!({"state":state,"commit":"a".repeat(40)});
            assert_eq!(
                parse(&done).is_ok(),
                matches!(state, "pushed" | "committed"),
                "{state}"
            );
        }
    }

    #[test]
    fn strict_plan_propagates_source_drift_and_never_creates_a_null_candidate() {
        let mut data = ready();
        data["validity"] = json!({"ok":false, "problems":[{
            "code":"Drift","message":"changed","repo":"hub",
            "detail":{"reason":"plan_expired","why":"source_changed"}
        }]});
        let err = parse(&data).unwrap_err();
        assert_eq!(err.code, Code::Drift);
        assert_eq!(err.detail.unwrap()["why"], "source_changed");
        data["plan_id"] = Value::Null;
        data["repos"] = json!([]);
        data["state"] = json!("done");
        data["validity"] = Value::Null;
        assert_eq!(parse(&data).unwrap_err().code, Code::NoCommit);
    }
}
