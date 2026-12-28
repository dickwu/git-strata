//! Field order matters: `schema_version` is always first.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use strata_types::{AgentName, BlobId, PlanId, RepoName, RunId, SessionId, TreeOid, serde_rfc3339};

use crate::file::{check_limit, check_version, invalid};
use crate::layout::{FINDINGS, OUTPUT, VERDICT, review_dir_name, step_dir_name, valid_step_name};
use crate::{HandoffFile, Result};

const REQUEST_BYTES: usize = 64 * 1024;
const VERDICT_BYTES: usize = 2048;

// External paths are data, not destinations for our writes. Do not resolve
// or open them; require a non-empty filesystem path without embedded NULs.
fn valid_path(path: &Path) -> bool {
    !path.as_os_str().is_empty() && !path.as_os_str().as_encoded_bytes().contains(&0)
}

fn valid_workspaces(repos: &BTreeMap<RepoName, Workspace>) -> bool {
    repos
        .values()
        .all(|r| r.workspace.is_absolute() && valid_path(&r.workspace))
}

/// UTC, with the same wire format as session timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Timestamp(#[serde(serialize_with = "serde_rfc3339::serialize")] pub SystemTime);

impl TryFrom<String> for Timestamp {
    type Error = String;

    fn try_from(text: String) -> std::result::Result<Self, String> {
        // The shared civil-date conversion assumes a nonzero day and uses
        // unsigned epoch seconds. Check those preconditions on untrusted input.
        let prefix = text.get(..19).ok_or("short handoff timestamp")?;
        let valid_shape = prefix
            .bytes()
            .zip(b"####-##-##T##:##:##")
            .all(|(c, &pattern)| {
                if pattern == b'#' {
                    c.is_ascii_digit()
                } else {
                    c == pattern
                }
            });
        if !valid_shape || &prefix[..4] < "1970" || &prefix[8..10] == "00" {
            return Err("invalid handoff timestamp".into());
        }
        serde_rfc3339::parse(&text).map(Self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u64,
    pub run_id: RunId,
    pub created: Timestamp,
    pub updated: Timestamp,
    pub created_by: CreatedBy,
    // These keys are nullable, not omissible (unlike created_by.agent).
    #[serde(deserialize_with = "Option::deserialize")]
    pub flow: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub session: Option<SessionId>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ticket: Option<String>,
    pub repos: BTreeMap<RepoName, Workspace>,
    pub root: PathBuf,
    pub state: RunState,
    #[serde(deserialize_with = "Option::deserialize")]
    pub closed_at: Option<Timestamp>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub session_gone_at: Option<Timestamp>,
    pub retention: Retention,
    pub steps: Vec<StepEntry>,
    pub reviews: Vec<ReviewEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatedBy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub workspace: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retention {
    pub keep_days: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RunState {
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepEntry {
    pub dir: String,
    pub index: u8,
    pub name: String,
    pub status: StepStatus,
    pub verdict: String,
    pub updated: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StepStatus {
    Pending,
    Ok,
    Failed,
    Blocked,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewEntry {
    pub dir: String,
    pub round: u8,
    pub scope: String,
    pub status: ReviewStatus,
    pub verdict: String,
    pub updated: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewStatus {
    Pending,
    Approved,
    ChangesRequested,
    Blocked,
}

impl HandoffFile for Manifest {
    const MAX_BYTES: usize = 256 * 1024;

    fn validate(&self) -> Result<()> {
        check_version(self.schema_version)?;
        if !valid_path(&self.root)
            || !self.root.is_absolute()
            || !self
                .root
                .ends_with(Path::new("handoff").join(self.run_id.as_str()))
            || self
                .flow
                .as_deref()
                .is_some_and(|name| !valid_step_name(name))
            || !valid_workspaces(&self.repos)
        {
            return Err(invalid(
                Self::SCHEMA_REASON,
                "invalid handoff root, workspace or flow",
            ));
        }
        let mut indices = BTreeSet::new();
        let mut names = BTreeSet::new();
        for step in &self.steps {
            let dir = step_dir_name(step.index, &step.name)?;
            if step.dir != dir
                || step.verdict != format!("steps/{dir}/{VERDICT}")
                || !indices.insert(step.index)
                || !names.insert(&step.name)
            {
                return Err(invalid(
                    Self::SCHEMA_REASON,
                    "invalid or duplicate manifest step",
                ));
            }
        }
        let mut reviews = BTreeSet::new();
        for review in &self.reviews {
            let dir = review_dir_name(review.round, &review.scope)?;
            if review.dir != dir
                || review.verdict != format!("reviews/{dir}/{VERDICT}")
                || !reviews.insert(&review.dir)
            {
                return Err(invalid(
                    Self::SCHEMA_REASON,
                    "invalid or duplicate manifest review",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub index: u8,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepInput {
    pub schema_version: u64,
    pub run_id: RunId,
    pub step: Step,
    pub created: Timestamp,
    pub instructions: PathBuf,
    pub inputs: Vec<Input>,
    pub vars: BTreeMap<String, String>,
    pub expects: StepExpects,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub name: String,
    pub kind: InputKind,
    pub path: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum InputKind {
    Markdown,
    Json,
    Text,
    Dir,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepExpects {
    pub output: String,
    pub verdict: String,
}

impl HandoffFile for StepInput {
    const MAX_BYTES: usize = REQUEST_BYTES;

    fn validate(&self) -> Result<()> {
        check_version(self.schema_version)?;
        step_dir_name(self.step.index, &self.step.name)?;
        if self.expects.output != OUTPUT
            || self.expects.verdict != VERDICT
            || !valid_path(&self.instructions)
            || self.inputs.iter().any(|i| !valid_path(&i.path))
        {
            return Err(invalid(
                Self::SCHEMA_REASON,
                "invalid step input or expected file path",
            ));
        }
        for value in self.vars.values() {
            check_limit(Self::SIZE_REASON, "vars", value.len(), 1024)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum VerdictKind {
    Step,
    Review,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepVerdict {
    pub schema_version: u64,
    pub run_id: RunId,
    pub kind: VerdictKind,
    pub step: Step,
    pub status: StepVerdictStatus,
    pub summary: String,
    pub output: String,
    pub artifacts: Vec<Artifact>,
    pub next: Option<String>,
    pub created: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StepVerdictStatus {
    Ok,
    Failed,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub path: PathBuf,
}

impl HandoffFile for StepVerdict {
    const MAX_BYTES: usize = VERDICT_BYTES;
    const SCHEMA_REASON: &'static str = "verdict_schema";
    const SIZE_REASON: &'static str = "verdict_size";

    fn validate(&self) -> Result<()> {
        check_version(self.schema_version)?;
        if self.kind != VerdictKind::Step
            || self.output != OUTPUT
            || step_dir_name(self.step.index, &self.step.name).is_err()
        {
            return Err(invalid(Self::SCHEMA_REASON, "invalid step verdict"));
        }
        check_limit(Self::SIZE_REASON, "summary", self.summary.len(), 512)?;
        check_limit(Self::SIZE_REASON, "artifacts", self.artifacts.len(), 8)?;
        if self.artifacts.iter().any(|a| !valid_path(&a.path)) {
            return Err(invalid(Self::SCHEMA_REASON, "invalid artifact path"));
        }
        Ok(())
    }
}

/// Only strict reviews and their flow state use this schema. Other documents
/// (including the manifest and ordinary step verdicts) stay at v1.
pub const EVIDENCE_SCHEMA: u64 = 2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoVersion {
    pub base_tree: TreeOid,
    pub tree: TreeOid,
}

/// The logical git trees and the fingerprint of the actual exported inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateVersion {
    pub plan_id: PlanId,
    pub repos: BTreeMap<RepoName, RepoVersion>,
    pub inputs: BlobId,
}

impl CandidateVersion {
    /// An explicit acknowledgement of the request the reviewer saw. A late
    /// writer cannot accidentally endorse a replacement in the same slot.
    pub fn evidence(&self, run: &RunId, round: u8, scope: &str) -> String {
        format!("{run}:{round}:{scope}:{}:{}", self.plan_id, self.inputs)
    }
}

fn review_version(schema: u64, version: Option<&CandidateVersion>, reason: &str) -> Result<()> {
    match (schema, version) {
        (crate::SCHEMA_VERSION, None) => Ok(()),
        (EVIDENCE_SCHEMA, Some(v)) if !v.repos.is_empty() => Ok(()),
        (n, _) if n > EVIDENCE_SCHEMA => check_version(n),
        _ => Err(invalid(reason, "review evidence does not match the schema")),
    }
}

// Omitted on v1. An explicit null must not turn a malformed v2 value into
// an admissible legacy field.
fn version_if_present<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<CandidateVersion>, D::Error> {
    CandidateVersion::deserialize(d).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    pub schema_version: u64,
    pub run_id: RunId,
    pub round: u8,
    pub scope: String,
    #[serde(
        default,
        deserialize_with = "version_if_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub version: Option<CandidateVersion>,
    pub created: Timestamp,
    pub target: ReviewTarget,
    pub criteria: Option<PathBuf>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub previous: Option<PreviousReview>,
    pub expects: ReviewExpects,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewTarget {
    pub session: SessionId,
    pub repos: BTreeMap<RepoName, Workspace>,
    pub diff_hint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousReview {
    pub verdict: String,
    pub findings: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewExpects {
    pub findings: String,
    pub verdict: String,
}

impl HandoffFile for ReviewRequest {
    const MAX_BYTES: usize = REQUEST_BYTES;
    const LATEST_VERSION: u64 = EVIDENCE_SCHEMA;

    fn validate(&self) -> Result<()> {
        review_version(
            self.schema_version,
            self.version.as_ref(),
            Self::SCHEMA_REASON,
        )?;
        review_dir_name(self.round, &self.scope)?;
        if self.expects.findings != FINDINGS
            || self.expects.verdict != VERDICT
            || self.criteria.as_deref().is_some_and(|p| !valid_path(p))
            || !valid_workspaces(&self.target.repos)
            || self
                .version
                .as_ref()
                .is_some_and(|v| !v.repos.keys().eq(self.target.repos.keys()))
        {
            return Err(invalid(Self::SCHEMA_REASON, "invalid review paths"));
        }
        match (&self.previous, self.round) {
            (None, 1) => Ok(()),
            (Some(prev), round) if round > 1 => {
                let dir = review_dir_name(round - 1, &self.scope)?;
                if prev.verdict == format!("reviews/{dir}/{VERDICT}")
                    && prev.findings == format!("reviews/{dir}/{FINDINGS}")
                {
                    return Ok(());
                }
                Err(invalid(
                    Self::SCHEMA_REASON,
                    "invalid previous review paths",
                ))
            }
            _ => Err(invalid(Self::SCHEMA_REASON, "invalid previous review")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewVerdict {
    pub schema_version: u64,
    pub run_id: RunId,
    pub kind: VerdictKind,
    pub round: u8,
    pub scope: String,
    #[serde(
        default,
        deserialize_with = "version_if_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub version: Option<CandidateVersion>,
    pub status: ReviewVerdictStatus,
    pub blocking: u64,
    pub non_blocking: u64,
    pub summary: String,
    pub findings: String,
    pub created: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewVerdictStatus {
    Approved,
    ChangesRequested,
    Blocked,
}

impl HandoffFile for ReviewVerdict {
    const MAX_BYTES: usize = VERDICT_BYTES;
    const LATEST_VERSION: u64 = EVIDENCE_SCHEMA;
    const SCHEMA_REASON: &'static str = "verdict_schema";
    const SIZE_REASON: &'static str = "verdict_size";

    fn validate(&self) -> Result<()> {
        review_version(
            self.schema_version,
            self.version.as_ref(),
            Self::SCHEMA_REASON,
        )?;
        if self.kind != VerdictKind::Review
            || self.findings != FINDINGS
            || review_dir_name(self.round, &self.scope).is_err()
        {
            return Err(invalid(Self::SCHEMA_REASON, "invalid review verdict"));
        }
        Ok(())
    }
}
