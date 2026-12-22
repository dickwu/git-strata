//! Looking at files. What is not there is an answer, not an error.

use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::path::Path;

use serde_json::json;
use strata_types::{Code, StrataError};

use crate::Result;

/// What was `read` at `path`; `None` when nothing is there.
fn found<T>(path: &Path, read: io::Result<T>) -> Result<Option<T>> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(None),
        Err(e) => {
            let message = format!("cannot read {}: {e}", path.display());
            let detail = json!({ "reason": "unreadable", "errno": e.raw_os_error() });
            Err(StrataError::new(Code::Unknown, message).with_detail(detail))
        }
    }
}

fn stat(path: &Path) -> Result<Option<Metadata>> {
    found(path, std::fs::symlink_metadata(path))
}

pub(super) fn present(path: &Path) -> Result<bool> {
    Ok(stat(path)?.is_some())
}

pub(super) fn is_dir(path: &Path) -> Result<bool> {
    Ok(stat(path)?.is_some_and(|m| m.is_dir()))
}

/// Whether something is in the directory `path`.
pub(super) fn filled(path: &Path) -> Result<bool> {
    let entries = found(path, std::fs::read_dir(path))?;
    Ok(entries.is_some_and(|mut entries| entries.next().is_some()))
}

/// The names in the directory `path`, sorted.
pub(super) fn names(path: &Path) -> Result<Vec<OsString>> {
    let read = || -> io::Result<Vec<OsString>> {
        std::fs::read_dir(path)?
            .map(|e| Ok(e?.file_name()))
            .collect()
    };
    let mut names = found(path, read())?.unwrap_or_default();
    names.sort();
    Ok(names)
}
