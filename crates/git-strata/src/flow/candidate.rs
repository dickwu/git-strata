//! Strict flow adapter. The daemon owns the plan and publication. The local
//! runner only exports its immutable trees, never a session checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use strata_flow::StrictPublish;
use strata_flow::runner::{Plan, PlanState};
use strata_handoff::{CandidateVersion, RepoVersion, io_error};
use strata_overlay::InputManifest;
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
    let snapshot = strata_overlay::input_manifest(&inputs)?;
    let stamp = snapshot.fingerprint()?;
    // A resume can find a change before it runs any command. Keep a private
    // diagnostic index outside the controlled inputs, never as evidence.
    if let Ok(file) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("input-stamps.json"))
    {
        let _ = serde_json::to_writer(BufWriter::new(file), &snapshot);
    }
    Ok(stamp)
}

fn saved_stamps(root: &Path, expected: &BlobId) -> Option<InputManifest> {
    const MAX: u64 = 64 << 20;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("input-stamps.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX {
        return None;
    }
    let saved: InputManifest = serde_json::from_reader(BufReader::new(file.take(MAX))).ok()?;
    (saved.fingerprint().ok()? == *expected).then_some(saved)
}

#[derive(Default)]
pub(super) struct Baseline(Option<(BlobId, InputManifest)>);

impl Baseline {
    pub(super) fn verify(&mut self, root: &Path, version: &CandidateVersion) -> Result<()> {
        let changed = || {
            StrataError::new(Code::Drift, "the exported candidate inputs changed")
                .with_detail(json!({"reason":"candidate_changed"}))
        };
        for (name, path) in [
            (".", root.to_owned()),
            ("inputs", root.join("inputs")),
            ("out", root.join("out")),
        ] {
            if !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                return Err(
                    changed().with_detail(json!({"reason":"candidate_changed","path":name}))
                );
            }
        }
        let current = strata_overlay::input_manifest(&root.join("inputs"))?;
        let stamp = current.fingerprint()?;
        if stamp == version.inputs {
            self.0 = Some((stamp, current));
            return Ok(());
        }
        // Only a freshly computed match can pass. The prior stamps explain
        // the refusal, even if a child also removed the on-disk index.
        let before = self
            .0
            .take()
            .filter(|(id, _)| *id == version.inputs)
            .map(|(_, snapshot)| snapshot)
            .or_else(|| saved_stamps(root, &version.inputs));
        let Some(before) = before else {
            return Err(changed());
        };
        let (count, paths) = current.changes(&before, 20);
        Err(changed().with_detail(json!({
            "reason":"candidate_changed", "changed_paths":paths, "changed_path_count":count,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_index_explains_drift_after_resume_but_can_never_approve_a_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let inputs = root.join("inputs");
        fs::create_dir_all(inputs.join("src/tool")).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        let before = strata_overlay::input_manifest(&inputs).unwrap();
        let version = CandidateVersion {
            plan_id: "plan-abcdefgh".to_owned().try_into().unwrap(),
            repos: BTreeMap::new(),
            inputs: before.fingerprint().unwrap(),
        };
        let index = root.join("input-stamps.json");
        fs::write(&index, serde_json::to_vec(&before).unwrap()).unwrap();
        let mut active = Baseline::default();
        active.verify(root, &version).unwrap();
        for i in 0..24 {
            fs::write(inputs.join(format!("src/tool/{i:02}")), "generated").unwrap();
        }
        let changed = Baseline::default()
            .verify(root, &version)
            .unwrap_err()
            .detail
            .unwrap();
        assert_eq!(changed["changed_paths"].as_array().unwrap().len(), 20);
        assert_eq!(changed["changed_paths"][19], "src/tool/19");
        assert_eq!(changed["changed_path_count"], 24);
        // A child cannot supply an alternative baseline for diagnostics.
        let fake = strata_overlay::input_manifest(&inputs).unwrap();
        fs::write(&index, serde_json::to_vec(&fake).unwrap()).unwrap();
        let refused = Baseline::default().verify(root, &version).unwrap_err();
        assert_eq!(refused.code, Code::Drift);
        assert!(refused.detail.unwrap().get("changed_paths").is_none());
        assert_eq!(
            active.verify(root, &version).unwrap_err().detail.unwrap(),
            changed
        );
        fs::remove_file(&index).unwrap();
        assert!(Baseline::default().verify(root, &version).is_err());
    }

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
