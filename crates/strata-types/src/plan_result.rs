//! How far a strict plan got in one repo (types.md, "Publish plans").
//!
//! One result per `(plan, repo)`, written step by step while the repo is
//! published. A later run, a status query and a restarted daemon all read it,
//! so none of them has to guess what an earlier run did.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::{CommitOid, PlanId, RepoName};

/// Where one step stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStep {
    /// There is no such step here: the repo does not push, or its sessions
    /// are not closed by the daemon.
    NotRequested,
    NotStarted,
    /// Begun, with its end not written down yet.
    Running,
    Done,
    /// The push: the remote said no, or nobody answered and the commit has
    /// been taken off the publish chain since.
    Rejected,
    /// The rebase and the close: put off. The daemon tries them again.
    Waiting,
    /// Begun, and nothing that is left says how it ended.
    Unknown,
}

/// The steps of a repo, each with an answer of its own: what becomes of a
/// push changes nothing about the commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSteps {
    /// The candidate as a commit object, which nobody sees yet.
    pub commit: PlanStep,
    /// The publish chain's ref, moved to that commit.
    #[serde(rename = "ref")]
    pub chain: PlanStep,
    pub push: PlanStep,
    /// The sessions, moved onto the commit.
    pub rebase: PlanStep,
    pub auto_close: PlanStep,
}

/// One repo of a plan that a run has claimed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRepoResult {
    pub plan: PlanId,
    pub repo: RepoName,
    /// The publish of the last run. Its row, its items and its entries in the
    /// ref audit have the same number.
    pub publish: u64,
    /// How many publishes the plan has begun in this repo. All but the last
    /// delivered nothing.
    pub attempts: u64,
    pub steps: PlanSteps,
    /// The commit, from the moment it exists. It is delivered once
    /// `steps.ref` is done.
    #[serde(default)]
    pub commit: Option<CommitOid>,
    /// What the chain's ref held before; `None`: there was no such ref.
    #[serde(default)]
    pub replaced: Option<CommitOid>,
    /// Why the push is `Rejected`: what the remote said, or that the commit is
    /// gone.
    #[serde(default)]
    pub push_message: Option<String>,
    /// When the last run claimed the repo.
    #[serde(with = "crate::serde_rfc3339")]
    pub claimed: SystemTime,
    #[serde(with = "crate::serde_rfc3339")]
    pub updated: SystemTime,
}

impl PlanRepoResult {
    /// The commit is on the publish chain. From here on it stays what it is.
    pub fn delivered(&self) -> bool {
        self.steps.chain == PlanStep::Done
    }

    /// A step that git or the remote can see has begun and has no end.
    pub fn unsettled(&self) -> bool {
        use PlanStep::{Running, Unknown};
        let steps = [self.steps.commit, self.steps.chain, self.steps.push];
        steps.iter().any(|step| matches!(step, Running | Unknown))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_result_round_trips_under_the_documented_names() {
        let raw = json!({
            "plan": "plan-abcdefgh",
            "repo": "app",
            "publish": 12,
            "attempts": 2,
            "steps": {
                "commit": "done", "ref": "done", "push": "rejected",
                "rebase": "waiting", "auto_close": "not_requested"
            },
            "commit": "1".repeat(40),
            "replaced": null,
            "push_message": "denied by policy",
            "claimed": "2026-12-22T10:00:00Z",
            "updated": "2026-12-22T10:00:05Z",
        });
        let result: PlanRepoResult = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(&result).unwrap(), raw);
        assert!(result.delivered() && !result.unsettled());
    }

    #[test]
    fn a_step_without_an_end_keeps_the_result_open() {
        use PlanStep::*;
        let at = SystemTime::UNIX_EPOCH;
        let result = |commit, chain, push| PlanRepoResult {
            plan: PlanId::try_from("plan-abcdefgh".to_owned()).unwrap(),
            repo: RepoName::try_from("app".to_owned()).unwrap(),
            publish: 1,
            attempts: 1,
            steps: PlanSteps {
                commit,
                chain,
                push,
                // The daemon catches up on these two.
                rebase: Unknown,
                auto_close: Running,
            },
            commit: None,
            replaced: None,
            push_message: None,
            claimed: at,
            updated: at,
        };
        assert!(result(Running, NotStarted, NotStarted).unsettled());
        assert!(result(Done, Unknown, NotStarted).unsettled());
        assert!(result(Done, Done, Running).unsettled());
        for push in [NotRequested, NotStarted, Done, Rejected] {
            let r = result(Done, Done, push);
            assert!(r.delivered() && !r.unsettled(), "{push:?}");
        }
        assert!(!result(NotStarted, NotStarted, NotStarted).delivered());
    }
}
