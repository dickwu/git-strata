//! Strict publish plans (types.md, "Publish plans"): what `publish --prepare`
//! pinned for a person to review and a later run to deliver.
//!
//! A plan holds facts and grants nothing. The run reads every one of them
//! again, and a push that needs a human needs one no less for having a plan.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    BaseGen, Batch, BlobId, CheckpointId, CommitOid, DepsSetId, PlanId, ReleaseGroup, RepoName,
    RepoPath, SessionId, TreeOid,
};

/// One reviewed publish of one or more repos.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishPlan {
    pub id: PlanId,
    #[serde(with = "crate::serde_rfc3339")]
    pub created: SystemTime,
    /// From here on no repo of the plan is started any more.
    #[serde(with = "crate::serde_rfc3339")]
    pub expires: SystemTime,
    /// The repos that get a commit, in the order they are published.
    pub repos: Vec<PlanRepo>,
    /// What was asked for and had landed before, with the proof of each.
    #[serde(default)]
    pub landed: Vec<PlanLanded>,
}

impl PublishPlan {
    pub fn repo(&self, name: &RepoName) -> Option<&PlanRepo> {
        self.repos.iter().find(|r| r.repo == *name)
    }

    /// Every session the request names, ascending.
    pub fn sessions(&self) -> BTreeSet<SessionId> {
        let batches = self.request().batches.into_iter();
        batches.map(|b| b.session).collect()
    }

    /// All that was asked for: every batch, and each landed selector as one.
    pub fn request(&self) -> ReleaseGroup {
        let batches = self.repos.iter().flat_map(|r| r.group().batches);
        let landed = self.landed.iter().map(|l| Batch {
            session: l.session.clone(),
            repo: l.repo.clone(),
            checkpoint: l.checkpoint,
            paths: vec![l.path.clone()],
        });
        ReleaseGroup {
            id: 0,
            batches: batches.chain(landed).collect(),
        }
    }
}

/// One repo of a plan: one commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRepo {
    pub repo: RepoName,
    pub batches: Vec<PlanBatch>,
    pub target: PlanTarget,
    /// The candidate: the only tree the plan ever commits in this repo.
    pub tree: TreeOid,
    /// `tree` against `target.base_tree`, by path.
    pub diff: Vec<PlanChange>,
    pub message: PlanMessage,
    /// The settings that decide what a run does, by config key.
    pub rules: BTreeMap<String, Value>,
    /// The repos its checks read at `../<name>`, and the version of each.
    #[serde(default)]
    pub siblings: Vec<PlanSibling>,
    /// Present only after all checks of the combined candidates succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<PlanValidation>,
}

/// The dependencies and commands checked against this exact candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanValidation {
    pub deps: DepsSetId,
    pub inputs_hash: String,
    pub checks_ran: u32,
    pub group_checks_ran: u32,
}

impl PlanRepo {
    /// What stages this repo again: the checkpoints the plan was made from,
    /// never a newer one.
    pub fn group(&self) -> ReleaseGroup {
        let batches = self.batches.iter().map(|b| Batch {
            session: b.session.clone(),
            repo: self.repo.clone(),
            checkpoint: b.checkpoint,
            paths: b.paths.clone(),
        });
        ReleaseGroup {
            id: 0,
            batches: batches.collect(),
        }
    }
}

/// What one session gives to the commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanBatch {
    pub session: SessionId,
    pub checkpoint: CheckpointId,
    /// The selectors the commit takes: files, or directories that stand for
    /// everything below them.
    pub paths: Vec<RepoPath>,
    /// The commit and base generation the workspace stood on.
    pub head: CommitOid,
    pub base: BaseGen,
    /// What `paths` stood for, both ends of a rename included.
    pub files: Vec<PlanFile>,
}

/// One selected path and what the workspace held there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanFile {
    pub path: RepoPath,
    pub kind: PlanFileKind,
    /// `kind: renamed`: where it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<RepoPath>,
    /// Absent for a deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<PlanContent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanFileKind {
    Added,
    Modified,
    /// Also the old path of a rename.
    Deleted,
    Renamed,
}

/// A file's git mode and the store's name for its bytes. The bytes of a
/// symlink (`120000`) are its target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanContent {
    #[serde(with = "octal")]
    pub mode: u32,
    pub blob: BlobId,
}

/// Where the commit goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTarget {
    pub branch: String,
    /// The baseline, and the parent of the commit: the top of the publish
    /// chain while that leads origin, else origin's tip.
    pub base: CommitOid,
    pub base_tree: TreeOid,
    /// origin's tip when the plan was made.
    pub origin: CommitOid,
}

/// One changed path of the candidate. `None` on one side: not there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanChange {
    pub path: String,
    #[serde(default)]
    pub old: Option<PlanObject>,
    #[serde(default)]
    pub new: Option<PlanObject>,
}

/// A git object as a tree names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanObject {
    #[serde(with = "octal")]
    pub mode: u32,
    pub oid: String,
}

/// The text the commit gets, chosen when the plan was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanMessage {
    /// `None`: the generated `strata publish <id> (<repo>)`.
    #[serde(default)]
    pub text: Option<String>,
    /// `flag`, `checkpoints` or `legacy`.
    pub source: String,
}

/// One repo beside the staged one while its checks run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSibling {
    pub repo: RepoName,
    /// The session whose workspace base it is; `None`: the repo's main tip.
    #[serde(default)]
    pub session: Option<SessionId>,
    pub base: BaseGen,
}

/// One requested selector that needs no commit. New content under it expires
/// the plan like a change in a file of a batch does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanLanded {
    pub repo: RepoName,
    pub session: SessionId,
    pub checkpoint: CheckpointId,
    pub path: RepoPath,
    /// What the workspace still held against its base there; empty once its
    /// base has the content too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PlanFile>,
    /// The publish whose commit holds the content.
    pub publish: u64,
    pub commit: CommitOid,
    /// That publish's push, as `already_published` reports it.
    #[serde(default)]
    pub push: Value,
}

/// A git mode the way git prints it: `"100755"`.
mod octal {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(mode: &u32, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{mode:06o}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
        let text = String::deserialize(d)?;
        u32::from_str_radix(&text, 8).map_err(|_| D::Error::custom(format!("git mode {text:?}")))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn plan() -> Value {
        let base = json!({ "repo": "app", "tree": "2".repeat(40), "deps": "a".repeat(64) });
        json!({
            "id": "plan-abcdefgh",
            "created": "2026-12-22T10:00:00Z",
            "expires": "2026-12-23T10:00:00Z",
            "repos": [{
                "repo": "app",
                "batches": [
                    {
                        "session": "s-bbbbbbbb", "checkpoint": 4, "paths": ["src"],
                        "head": "1".repeat(40), "base": base,
                        "files": [
                            { "path": "src/new", "kind": "renamed", "from": "src/old",
                              "content": { "mode": "100755", "blob": "b".repeat(64) } },
                            { "path": "src/old", "kind": "deleted" },
                        ]
                    },
                    {
                        "session": "s-aaaaaaaa", "checkpoint": 9, "paths": ["b.txt"],
                        "head": "1".repeat(40), "base": base, "files": []
                    }
                ],
                "target": { "branch": "main", "base": "1".repeat(40), "base_tree": "2".repeat(40), "origin": "1".repeat(40) },
                "tree": "3".repeat(40),
                "diff": [{ "path": "src/old", "old": { "mode": "100644", "oid": "4".repeat(40) }, "new": null }],
                "message": { "text": "ship it", "source": "flag" },
                "rules": { "publish.push": true },
                "siblings": [{ "repo": "lib", "session": null, "base": { "repo": "lib", "tree": "5".repeat(40), "deps": "a".repeat(64) } }]
            }],
            "landed": [{ "repo": "app", "session": "s-cccccccc", "checkpoint": 4, "path": "a.txt", "publish": 3,
                         "commit": "6".repeat(40), "push": { "kind": "Pushed" } }]
        })
    }

    #[test]
    fn a_plan_round_trips_and_tolerates_new_fields() {
        let raw = plan();
        let parsed: PublishPlan = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), raw);
        let mode = parsed.repos[0].batches[0].files[0]
            .content
            .as_ref()
            .unwrap()
            .mode;
        assert_eq!(mode, 0o100755);

        let mut newer = raw;
        newer["added_later"] = json!(1);
        newer["repos"][0]["added_later"] = json!({});
        assert_eq!(
            serde_json::from_value::<PublishPlan>(newer).unwrap(),
            parsed
        );
    }

    #[test]
    fn a_mode_that_is_not_octal_is_refused() {
        let mut raw = plan();
        raw["repos"][0]["batches"][0]["files"][0]["content"]["mode"] = json!("rwx");
        assert!(serde_json::from_value::<PublishPlan>(raw).is_err());
    }

    #[test]
    fn a_plan_repo_stages_from_its_own_checkpoints() {
        let parsed: PublishPlan = serde_json::from_value(plan()).unwrap();
        let group = parsed.repos[0].group();
        assert_eq!(group.batches.len(), 2);
        assert_eq!(u64::from(group.batches[0].checkpoint), 4);
        let paths: Vec<&str> = group.batches[0].paths.iter().map(|p| p.as_str()).collect();
        assert_eq!(paths, ["src"]);

        // The whole request has what had landed, too.
        let request = parsed.request().batches;
        let paths: Vec<&str> = request.iter().map(|b| b.paths[0].as_str()).collect();
        assert_eq!(paths, ["src", "b.txt", "a.txt"]);
        let sessions = parsed.sessions();
        let sessions: Vec<&str> = sessions.iter().map(|s| s.as_str()).collect();
        assert_eq!(sessions, ["s-aaaaaaaa", "s-bbbbbbbb", "s-cccccccc"]);
    }
}
