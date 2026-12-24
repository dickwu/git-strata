//! §5.7 step 13: the times of the files that a move puts in place.
//!
//! What a base has in it is as old as the export of that base, and a session can
//! come to it much later. Meanwhile it may have built something. To cargo and
//! make, a file that is older than what was made from it has not changed, and the
//! build caches move along: they would go on using what the old file gave.

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use strata_apfs::FileMeta;
use strata_types::{BaseManifest, Code, RepoPath};

use crate::Result;

/// Makes every file in the tree at `staging` that is not the same in the bases
/// `old` and `new` as new as a checkout would, and returns those files. Any
/// other is never older than it is in the workspace `ws`: a build may know it
/// with a change that was undone since, or that an earlier move brought.
/// `overlay::project` has done as much for the session's own changes.
pub(crate) fn renew(
    staging: &Path,
    ws: &Path,
    old: &BaseManifest,
    new: &BaseManifest,
) -> Result<Vec<RepoPath>> {
    let mut changed = Vec::new();
    for (path, entry) in &new.entries {
        if old.entries.get(path) != Some(entry) {
            changed.push(path.clone());
            continue;
        }
        strata_apfs::check_walk_stop()?;
        if let Some(at) = modified(ws, path)
            && modified(staging, path).is_some_and(|given| given < at)
        {
            set(staging, path, at)?;
        }
    }
    touch(staging, &changed)?;
    Ok(changed)
}

/// Makes each of `files` in the tree at `root` as new as it can be. One that
/// fails does not keep the others from it. Somebody may write to them meanwhile,
/// so each gets the time at which it has its turn.
pub(crate) fn touch(root: &Path, files: &[RepoPath]) -> Result<()> {
    let done = files.iter().map(|path| set(root, path, SystemTime::now()));
    done.fold(Ok(()), Result::and)
}

fn modified(root: &Path, path: &RepoPath) -> Option<SystemTime> {
    let md = fs::symlink_metadata(root.join(path.as_str())).ok()?;
    md.modified().ok().filter(|_| md.is_file())
}

fn set(root: &Path, path: &RepoPath, at: SystemTime) -> Result<()> {
    let meta = FileMeta {
        mtime: Some(at),
        ..Default::default()
    };
    match strata_apfs::open_rooted_file(root, path) {
        Ok(file) => strata_apfs::set_file_meta(&file, &meta),
        // A link, or the session has something else there or nothing.
        Err(e)
            if matches!(
                e.code,
                Code::NoSuchPath | Code::NotDirectory | Code::IsDirectory | Code::NotFile
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}
