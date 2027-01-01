//! The merged schema. Templates and conditions are still source strings.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use strata_handoff::Retention;
use strata_types::{RepoName, RepoPath, WebhookName};

pub const SCHEMA_VERSION: u64 = 1;

/// `repos` and `branches` are instructions for assembly, not flow fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    pub schema_version: u64,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub defaults: StepDefaults,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    #[serde(default = "lock_hold_secs")]
    pub lock_hold_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cutoff: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub webhooks: BTreeMap<WebhookName, WebhookOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Retention>,
    /// External pre-wait, run by the runner after the flow lock is held and
    /// before step 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_until: Option<WaitUntil>,
    /// Run the named tests and review on one strict publish plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_publish: Option<StrictPublish>,
    pub steps: Vec<Step>,
}

/// The selectors belong to the run's source session. Each round checkpoints
/// exactly these paths. The tests, review loop and publish gate are consecutive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrictPublish {
    pub paths: BTreeMap<RepoName, Vec<RepoPath>>,
    pub tests: Vec<String>,
    /// Raw text templates, rendered once when a new plan is captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub message_for: BTreeMap<RepoName, String>,
}

impl StrictPublish {
    pub(crate) fn review_index(&self) -> usize {
        self.tests.len()
    }

    pub(crate) fn protects(&self, index: u8) -> bool {
        usize::from(index) <= self.review_index() + 2
    }
}

/// Flow-level `wait_until`: poll a shell command until it exits 0 and stays
/// 0 for `settle_secs`, before step 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitUntil {
    /// `/bin/sh -c` script, a shell template like a step's `run`.
    pub command: String,
    /// Seconds between probes (default 5, at least 1).
    #[serde(default = "wait_until_interval_secs")]
    pub interval_secs: u64,
    /// Consecutive exit-0 stability required before step 1 (default 0).
    #[serde(default)]
    pub settle_secs: u64,
    /// Give up (park `wait_until_timeout`) after this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

fn wait_until_interval_secs() -> u64 {
    5
}

fn lock_hold_secs() -> u64 {
    14400
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StepDefaults {
    pub timeout_secs: u64,
    pub error_policy: ErrorPolicy,
    pub max_retries: u8,
    #[serde(skip_serializing_if = "default_delay")]
    pub retry_delay_secs: u64,
    #[serde(skip_serializing_if = "is_default")]
    pub retry_then: FailureAction,
    pub capture_mode: CaptureMode,
}

impl Default for StepDefaults {
    fn default() -> Self {
        Self {
            timeout_secs: 3600,
            error_policy: ErrorPolicy::Abort,
            max_retries: 0,
            retry_delay_secs: 10,
            retry_then: FailureAction::Abort,
            capture_mode: CaptureMode::Stdout,
        }
    }
}

fn default_delay(seconds: &u64) -> bool {
    *seconds == StepDefaults::default().retry_delay_secs
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Keep the four command forms and the presence of `args` distinct for static
/// validation. An absent step policy inherits the corresponding flow default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<Gate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_loop: Option<ReviewLoop>,
    /// `gate: "deps"` only (§4.11): whose proposals the gate looks at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<GateScope>,
    /// `gate: "deps"` only: the repos it checks. Default: every repo the
    /// flow names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<RepoName>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_mode: Option<CaptureMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_after: Vec<CaptureAfter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_policy: Option<ErrorPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_delay_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_then: Option<FailureAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub lock_wait_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cutoff: Option<StepCutoff>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub milestone: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub idempotent: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub after_human: AfterHuman,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureAfter {
    pub name: String,
    pub run: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewLoop {
    pub scope: String,
    #[serde(default = "max_rounds")]
    pub max_rounds: u8,
    #[serde(default = "on_exhausted")]
    pub on_exhausted: FailureAction,
    pub review: ReviewCommand,
    pub fix: ReviewCommand,
}

impl Flow {
    /// Every repo the flow names: its own, each step's, and each review
    /// command's, sorted and without repeats. A deps gate's default
    /// `repos` (§4.11), and the repos of a review request.
    pub fn named_repos(&self) -> Vec<RepoName> {
        let mut repos = std::collections::BTreeSet::new();
        repos.extend(self.repo.iter().cloned());
        if let Some(strict) = &self.strict_publish {
            repos.extend(strict.paths.keys().cloned());
        }
        for step in &self.steps {
            repos.extend(step.repo.iter().cloned());
            if let Some(review) = &step.review_loop {
                repos.extend(review.review.repo.iter().cloned());
                repos.extend(review.fix.repo.iter().cloned());
            }
        }
        repos.into_iter().collect()
    }
}

fn max_rounds() -> u8 {
    2
}

fn on_exhausted() -> FailureAction {
    FailureAction::Park
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCommand {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    Deps,
    Publish,
}

/// `gate: "deps"`'s `scope` (§4.11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateScope {
    /// Only proposals whose origin is the run's session.
    #[default]
    Session,
    /// Every pending proposal on the gate's repos.
    Repo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    Stdout,
    Stderr,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorPolicy {
    Abort,
    Park,
    Retry,
}

/// Unlike `error_policy`, neither `retry_then` nor `on_exhausted` can retry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureAction {
    #[default]
    Abort,
    Park,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterHuman {
    #[default]
    Rerun,
    Verify,
    AssumeDone,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StepCutoff {
    At(String),
    #[serde(with = "disabled")]
    Disabled,
}

/// A flow can only narrow subscriptions, never change the destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum WebhookOverride {
    Events {
        events: Vec<String>,
    },
    #[serde(with = "disabled")]
    Disabled,
}

// Both unions use the JSON literal `false`, not a general boolean or null.
mod disabled {
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub fn serialize<S: Serializer>(serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(false)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
        if bool::deserialize(deserializer)? {
            return Err(de::Error::custom("expected false"));
        }
        Ok(())
    }
}
