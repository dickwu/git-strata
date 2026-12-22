//! What is in the way of a merge although no checkpoint has it.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use strata_apfs::{FileKind, IoSide, attrs_of, case_fold_key, classify_io_error};
use strata_overlay::{Merge, MergeConflict, MergeConflictKind};
use strata_types::{Code, EntryKind, RepoPath};

use crate::Result;
use crate::seed::ancestors;

/// Add a conflict to `merge` for every new file it would put where the
/// parent's workspace `ws` has something no checkpoint has, such as a file
/// git ignores. A merge replaces only what can be restored.
pub(super) fn add_to(mut merge: Merge, ws: &Path, case_sensitive: bool) -> Result<Merge> {
    let key = |p: &str| {
        if case_sensitive {
            p.to_owned()
        } else {
            case_fold_key(p)
        }
    };
    let gone = merge.apply.entries.iter().filter_map(|e| match &e.kind {
        EntryKind::Deleted => Some(&e.path),
        EntryKind::Renamed { from, .. } => Some(from),
        _ => None,
    });
    let gone: BTreeSet<String> = gone.map(|p| key(p.as_str())).collect();
    let goes = |p: &str| gone.contains(&key(p));
    for e in &merge.apply.entries {
        let blob = match &e.kind {
            EntryKind::Added { blob }
            | EntryKind::Untracked { blob }
            | EntryKind::Renamed { blob, .. } => blob,
            EntryKind::Modified { .. } | EntryKind::Deleted => continue,
        };
        if is_taken(ws, &e.path, &goes)? {
            merge.conflicts.push(MergeConflict {
                path: e.path.clone(),
                kind: MergeConflictKind::Occupied,
                ours_path: None,
                theirs_path: Some(e.path.clone()),
                base: None,
                ours: None,
                theirs: Some(blob.clone()),
                hunks: Vec::new(),
            });
        }
    }
    Ok(merge)
}

/// Whether something is at `path`, or where a directory on the way to it has
/// to be, that is still there once the merge took away what `goes`.
fn is_taken(ws: &Path, path: &RepoPath, goes: &dyn Fn(&str) -> bool) -> Result<bool> {
    for dir in ancestors(path) {
        match attrs_of(ws, &dir) {
            Ok(at) if at.kind == FileKind::Dir => {}
            Ok(_) => return Ok(!goes(dir.as_str())),
            Err(e) if e.code == Code::NoSuchPath => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    match attrs_of(ws, path) {
        Ok(at) if at.kind == FileKind::Dir => stays(ws, path.as_str(), goes),
        Ok(_) => Ok(!goes(path.as_str())),
        Err(e) if e.code == Code::NoSuchPath => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the directory `dir` is still there then. One that is empty now
/// stays: it goes only with the last file in it.
fn stays(ws: &Path, dir: &str, goes: &dyn Fn(&str) -> bool) -> Result<bool> {
    let at = ws.join(dir);
    let failed = |e: std::io::Error| classify_io_error(&e, IoSide::Read, &at);
    let mut empty = true;
    for entry in fs::read_dir(&at).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        empty = false;
        let name = entry.file_name();
        let Some(path) = name.to_str().map(|name| format!("{dir}/{name}")) else {
            return Ok(true);
        };
        let left = if entry.file_type().map_err(failed)?.is_dir() {
            stays(ws, &path, goes)?
        } else {
            !goes(&path)
        };
        if left {
            return Ok(true);
        }
    }
    Ok(empty)
}
