//! Common codec for the five handoff documents. In particular, never pass a
//! draft directly to serde: its byte limit and version precede validation.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{Code, StrataError};

use crate::Result;
use crate::storage::io_error;

pub const SCHEMA_VERSION: u64 = 1;

// Only a probe, not a document schema. All other keys must be ignored here:
// a future version need not have any of the v1 fields.
#[derive(Deserialize)]
struct Version {
    schema_version: u64,
}

pub(crate) fn check_version(version: u64) -> Result<()> {
    check_through(version, SCHEMA_VERSION)
}

fn check_through(version: u64, latest: u64) -> Result<()> {
    if version > latest {
        return Err(
            StrataError::new(Code::Unsupported, "unsupported handoff schema version")
                .with_detail(json!({"reason": "handoff_schema", "schema_version": version})),
        );
    }
    if version < SCHEMA_VERSION {
        return Err(invalid("handoff_schema", "invalid handoff schema version"));
    }
    Ok(())
}

pub(crate) fn invalid(reason: &str, message: &str) -> StrataError {
    StrataError::new(Code::InvalidInput, message).with_detail(json!({"reason": reason}))
}

pub(crate) fn check_limit(reason: &str, field: &str, size: usize, limit: usize) -> Result<()> {
    if size > limit {
        return Err(
            StrataError::new(Code::TooLarge, format!("handoff {field} exceeds its limit"))
                .with_detail(json!({"reason": reason, "field": field, "limit": limit})),
        );
    }
    Ok(())
}

pub trait HandoffFile: Serialize + DeserializeOwned {
    const MAX_BYTES: usize;
    const LATEST_VERSION: u64 = SCHEMA_VERSION;
    const SCHEMA_REASON: &'static str = "handoff_schema";
    const SIZE_REASON: &'static str = "handoff_size";

    /// Version and field constraints. `encode` also checks the final byte count.
    fn validate(&self) -> Result<()>;

    fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|_| invalid(Self::SCHEMA_REASON, "cannot encode handoff JSON"))?;
        check_limit(Self::SIZE_REASON, "file", bytes.len(), Self::MAX_BYTES)?;
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        check_limit(Self::SIZE_REASON, "file", bytes.len(), Self::MAX_BYTES)?;
        // Do not put serde diagnostics (which can quote draft contents) on the wire.
        let bad_json = || invalid(Self::SCHEMA_REASON, "invalid handoff JSON");
        let version: Version = serde_json::from_slice(bytes).map_err(|_| bad_json())?;
        check_through(version.schema_version, Self::LATEST_VERSION)?;
        let value: Self = serde_json::from_slice(bytes).map_err(|_| bad_json())?;
        value.validate()?;
        Ok(value)
    }

    /// A lock-free snapshot, also suitable for a CLI-supplied draft path.
    fn read(path: &Path) -> Result<Self> {
        let bytes = read_bytes(
            path,
            Self::MAX_BYTES,
            Self::SCHEMA_REASON,
            Self::SIZE_REASON,
        )?;
        Self::decode(&bytes)
    }
}

pub(crate) fn read_bytes(
    path: &Path,
    limit: usize,
    schema_reason: &str,
    size_reason: &str,
) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(invalid(schema_reason, "expected a regular handoff file"));
    }
    check_limit(size_reason, "file", meta.len() as usize, limit)?;
    // Bound the actual read too, even when a draft grows after fstat.
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    check_limit(size_reason, "file", bytes.len(), limit)?;
    Ok(bytes)
}
