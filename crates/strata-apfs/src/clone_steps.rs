//! `clone_tree_stoppable` (§5.4): a tree clone that heeds `with_walk_stop`.
//!
//! One `clonefile(2)` cannot be interrupted, and those on one volume slow each
//! other down. A tree with its dependencies in it can take half a minute, and
//! whoever waits for that clone, or makes another, loses as long.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use strata_types::RepoPath;
use unicode_normalization::is_nfc;

use crate::Result;
use crate::eintr::retry_eintr;
use crate::error::{IoSide, classify_io_error};
use crate::meta::{FileMeta, set_file_meta};
use crate::rooted::open_rooted;
use crate::rooted_write::{check_tree_clone, clone_file_rooted, clone_tree_rooted, mkdir_rooted};
use crate::walk::{check_walk_stop, walk_can_stop};

/// A directory with this many directories in it holds packages (`node_modules`,
/// its `.bun`), and each of them is cloned by itself. An isolated `node_modules`
/// has mostly links and such a `.bun` in it.
const MANY_DIRS: usize = 64;

/// A directory this far below the top is always cloned whole.
const WHOLE_LEVEL: usize = 3;

struct Entry {
    name: String,
    is_dir: bool,
}

/// [`clone_tree_rooted`], but under `with_walk_stop` not in one call: the top
/// directory is made here, and so are the few that hold very many others, and
/// what they hold is cloned entry by entry. The flag is looked at before each.
/// Once it is up the error is that of a stopped walk, and what was made so far
/// stays under `root/dst`. The directories made here take over only the permission
/// bits, not flags, times, extended attributes or ACLs.
pub fn clone_tree_stoppable(src: &Path, root: &Path, dst: &RepoPath) -> Result<()> {
    if !walk_can_stop() {
        return clone_tree_rooted(src, root, dst);
    }
    check_tree_clone(src, root, dst)?;
    clone_level(src, root, dst, 0)
}

fn clone_level(src: &Path, root: &Path, dst: &RepoPath, level: usize) -> Result<()> {
    check_walk_stop()?;
    let Some(entries) = entries_apart(src, level)? else {
        return clone_tree_rooted(src, root, dst);
    };
    mkdir_rooted(root, dst, 0o700, false)?;
    for Entry { name, is_dir } in entries {
        let from = src.join(&name);
        let to = RepoPath::try_from(format!("{dst}/{name}"))?;
        if is_dir {
            clone_level(&from, root, &to, level + 1)?;
        } else {
            check_walk_stop()?;
            clone_file_rooted(&from, root, &to, None)?;
        }
    }
    // Last: `src` can be read-only.
    let md = retry_eintr(|| fs::symlink_metadata(src))
        .map_err(|e| classify_io_error(&e, IoSide::Read, src))?;
    let meta = FileMeta {
        mode: Some(md.permissions().mode()),
        ..Default::default()
    };
    set_file_meta(&open_rooted(root, dst)?, &meta)
}

/// What is in `dir`, to clone entry by entry. `None` when `dir` is cloned
/// whole: at `WHOLE_LEVEL`, below the top with fewer than `MANY_DIRS`
/// directories in it and none that is taken apart itself, or when an entry has a
/// name that a `RepoPath` would not keep as it is, so that only a clone of the
/// whole directory does.
fn entries_apart(dir: &Path, level: usize) -> Result<Option<Vec<Entry>>> {
    if level >= WHOLE_LEVEL {
        return Ok(None);
    }
    let failed = |e| classify_io_error(&e, IoSide::Read, dir);
    let mut entries = Vec::new();
    for entry in retry_eintr(|| fs::read_dir(dir)).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let is_dir = entry.file_type().map_err(failed)?.is_dir();
        match entry.file_name().into_string() {
            Ok(name) if is_nfc(&name) => entries.push(Entry { name, is_dir }),
            _ => return Ok(None),
        }
    }
    let mut apart = level == 0 || entries.iter().filter(|e| e.is_dir).count() >= MANY_DIRS;
    for Entry { name, .. } in entries.iter().filter(|e| e.is_dir) {
        apart = apart || entries_apart(&dir.join(name), level + 1)?.is_some();
    }
    Ok(apart.then_some(entries))
}
