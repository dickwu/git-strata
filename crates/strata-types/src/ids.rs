use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::error::{Code, StrataError};

fn invalid(message: impl Into<String>) -> StrataError {
    StrataError::new(Code::InvalidInput, message)
}

fn hex_ok(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn base32_ok(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoName(String);

impl RepoName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoName {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() || value == "." || value == ".." {
            return Err(invalid("repo name is empty or reserved"));
        }
        if !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        {
            return Err(invalid("repo name has illegal characters"));
        }
        Ok(Self(value))
    }
}

impl From<RepoName> for String {
    fn from(value: RepoName) -> Self {
        value.0
    }
}

impl std::fmt::Display for RepoName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

const SHORT_NAME_MAX_LEN: usize = 64;

fn valid_short_name(value: &str) -> bool {
    (1..=SHORT_NAME_MAX_LEN).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Which AI agent created a session (`claude-code`, `codex`, `cursor-agent`,
/// or any `STRATA_AGENT` / `--agent` value): 1-64 of `[A-Za-z0-9._-]`,
/// starting with a letter or digit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentName(String);

impl AgentName {
    pub const MAX_LEN: usize = SHORT_NAME_MAX_LEN;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AgentName {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !valid_short_name(&value) {
            return Err(invalid(format!(
                "agent name {value:?} must be 1-64 of [A-Za-z0-9._-] starting with a letter or digit (set STRATA_AGENT or --agent to e.g. claude-code)"
            ))
            .with_detail(serde_json::json!({ "reason": "agent" })));
        }
        Ok(Self(value))
    }
}

impl From<AgentName> for String {
    fn from(value: AgentName) -> Self {
        value.0
    }
}

impl std::fmt::Display for AgentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The key of a `[webhooks.<name>]` table, with the same syntax as [`AgentName`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WebhookName(String);

impl WebhookName {
    pub const MAX_LEN: usize = SHORT_NAME_MAX_LEN;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for WebhookName {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !valid_short_name(&value) {
            return Err(invalid(
                "webhook name must be 1-64 of [A-Za-z0-9._-] starting with a letter or digit",
            ));
        }
        Ok(Self(value))
    }
}

impl From<WebhookName> for String {
    fn from(value: WebhookName) -> Self {
        value.0
    }
}

impl std::fmt::Display for WebhookName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepoId(PathBuf);

impl RepoId {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn get(&self) -> &Path {
        &self.0
    }
}

impl std::fmt::Display for RepoId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionId {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let Some(rest) = value.strip_prefix("s-") else {
            return Err(invalid("session id must start with s-"));
        };
        if !base32_ok(rest, 8) {
            return Err(invalid(
                "session id must be s- plus 8 lowercase base32 characters",
            ));
        }
        Ok(Self(value))
    }
}

impl From<SessionId> for String {
    fn from(value: SessionId) -> Self {
        value.0
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A handoff run's directory name: `r-` followed by ten lowercase base32 characters.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunId(String);

impl RunId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RunId {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let Some(rest) = value.strip_prefix("r-") else {
            return Err(invalid("run id must start with r-"));
        };
        if !base32_ok(rest, 10) {
            return Err(invalid(
                "run id must be r- plus 10 lowercase base32 characters",
            ));
        }
        Ok(Self(value))
    }
}

impl From<RunId> for String {
    fn from(value: RunId) -> Self {
        value.0
    }
}

impl std::fmt::Display for RunId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A snapshot's id: `snap-` followed by eight lowercase base32 characters.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SnapshotId(String);

impl SnapshotId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SnapshotId {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let Some(rest) = value.strip_prefix("snap-") else {
            return Err(invalid("snapshot id must start with snap-"));
        };
        if !base32_ok(rest, 8) {
            return Err(invalid(
                "snapshot id must be snap- plus 8 lowercase base32 characters",
            ));
        }
        Ok(Self(value))
    }
}

impl From<SnapshotId> for String {
    fn from(value: SnapshotId) -> Self {
        value.0
    }
}

impl std::fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A strict publish plan's id: `plan-` followed by eight lowercase base32
/// characters. It names a plan and authorizes nothing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PlanId(String);

impl PlanId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PlanId {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let Some(rest) = value.strip_prefix("plan-") else {
            return Err(invalid("plan id must start with plan-"));
        };
        if !base32_ok(rest, 8) {
            return Err(invalid(
                "plan id must be plan- plus 8 lowercase base32 characters",
            ));
        }
        Ok(Self(value))
    }
}

impl From<PlanId> for String {
    fn from(value: PlanId) -> Self {
        value.0
    }
}

impl std::fmt::Display for PlanId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! hex_id {
    ($name:ident, $len:literal, $what:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = StrataError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if !hex_ok(&value, $len) {
                    return Err(invalid(concat!($what, " has the wrong form")));
                }
                Ok(Self(value))
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

hex_id!(TreeOid, 40, "tree oid");
hex_id!(CommitOid, 40, "commit oid");
hex_id!(BlobId, 64, "blob id");
hex_id!(DepsSetId, 64, "deps set id");

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoPath(String);

impl RepoPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoPath {
    type Error = StrataError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let normalized: String = value.nfc().collect();
        if normalized.is_empty()
            || normalized.starts_with('/')
            || normalized.ends_with('/')
            || normalized.contains("//")
        {
            return Err(invalid(
                "repo path must be relative, without empty segments",
            ));
        }
        for segment in normalized.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(invalid("repo path contains an empty, '.' or '..' segment"));
            }
        }
        Ok(Self(normalized))
    }
}

impl From<RepoPath> for String {
    fn from(value: RepoPath) -> Self {
        value.0
    }
}

impl std::fmt::Display for RepoPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! num_id {
    ($name:ident, $what:literal) => {
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(try_from = "u64", into = "u64")]
        pub struct $name(u64);

        impl $name {
            pub fn get(self) -> u64 {
                self.0
            }
        }

        impl TryFrom<u64> for $name {
            type Error = StrataError;

            fn try_from(value: u64) -> Result<Self, Self::Error> {
                if value > i64::MAX as u64 {
                    return Err(invalid(concat!($what, " exceeds i64::MAX")));
                }
                Ok(Self(value))
            }
        }

        impl From<$name> for u64 {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl From<i64> for $name {
            fn from(value: i64) -> Self {
                Self(value as u64)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

num_id!(CheckpointId, "checkpoint id");
num_id!(ProposalId, "proposal id");

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ViewId(String);

impl ViewId {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn get(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ViewId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Code, PlanId, RunId, SnapshotId};

    #[test]
    fn run_id_round_trips_as_a_plain_string() {
        for raw in ["r-k3q7xm2abc", "r-az234567az", "r-abcdefghij"] {
            let id = RunId::try_from(raw.to_owned()).unwrap();
            assert_eq!(id.as_str(), raw);
            assert_eq!(id.to_string(), raw);
            let json = serde_json::to_value(&id).unwrap();
            assert_eq!(json, raw);
            assert_eq!(serde_json::from_value::<RunId>(json).unwrap(), id);
            assert_eq!(String::from(id), raw);
        }
    }

    #[test]
    fn run_id_rejects_wrong_prefix_length_or_alphabet() {
        for raw in [
            "abcdefghij",
            "s-abcdefghij",
            "R-abcdefghij",
            "r-abcdefghi",
            "r-abcdefghijk",
            "r-abcdefghiJ",
            "r-abcdefghi0",
            "r-abcdefghi1",
            "r-abcdefghi8",
            "r-abcdefghi9",
            "r-abcdefghé",
            "r-abcdefghi/",
            "r-abcdefghi ",
            "r-abcdefghij\n",
        ] {
            let err = RunId::try_from(raw.to_owned()).unwrap_err();
            assert_eq!(err.code, Code::InvalidInput, "{raw:?}");
            assert!(
                serde_json::from_value::<RunId>(raw.into()).is_err(),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn snapshot_id_is_snap_plus_eight_base32_characters() {
        for raw in ["snap-abcdefgh", "snap-az234567"] {
            let id = SnapshotId::try_from(raw.to_owned()).unwrap();
            assert_eq!((id.as_str(), id.to_string().as_str()), (raw, raw));
            let json = serde_json::to_value(&id).unwrap();
            assert_eq!(json, raw);
            assert_eq!(serde_json::from_value::<SnapshotId>(json).unwrap(), id);
            assert_eq!(String::from(id), raw);
        }
        for raw in [
            "abcdefgh",
            "s-abcdefgh",
            "Snap-abcdefgh",
            "snap-abcdefg",
            "snap-abcdefghi",
            "snap-abcdefgH",
            "snap-abcdefg1",
            "snap-abcdefg/",
            "snap-abcdefgh\n",
        ] {
            let err = SnapshotId::try_from(raw.to_owned()).unwrap_err();
            assert_eq!(err.code, Code::InvalidInput, "{raw:?}");
        }
    }

    #[test]
    fn plan_id_is_plan_plus_eight_base32_characters() {
        for raw in ["plan-abcdefgh", "plan-az234567"] {
            let id = PlanId::try_from(raw.to_owned()).unwrap();
            assert_eq!((id.as_str(), id.to_string().as_str()), (raw, raw));
            let json = serde_json::to_value(&id).unwrap();
            assert_eq!(json, raw);
            assert_eq!(serde_json::from_value::<PlanId>(json).unwrap(), id);
            assert_eq!(String::from(id), raw);
        }
        for raw in [
            "abcdefgh",
            "snap-abcdefgh",
            "Plan-abcdefgh",
            "plan-abcdefg",
            "plan-abcdefghi",
            "plan-abcdefgH",
            "plan-abcdefg1",
            "plan-abcdefgh\n",
        ] {
            let err = PlanId::try_from(raw.to_owned()).unwrap_err();
            assert_eq!(err.code, Code::InvalidInput, "{raw:?}");
        }
    }
}
