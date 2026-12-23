//! What is in the way of a merge although no checkpoint has it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use strata_apfs::{FileKind, IoSide, attrs_of, case_fold_key, classify_io_error};
use strata_overlay::{Merge, MergeConflict, MergeConflictKind, Overlay, workspace_side};
use strata_types::{BlobId, Code, EntryKind, RepoPath};

use super::sides::Side;
use crate::Result;
use crate::seed::ancestors;
use crate::sys::real_dir;

/// Add a conflict to `merge` for every new file that has no room in the
/// parent's workspace `ws`, because something is there that no checkpoint has,
/// such as a file git ignores. `ours` is the state of the parent. What is in
/// it can be restored, and a merge may replace that.
pub(super) fn add_to(
    mut merge: Merge,
    ws: &Path,
    side: &Side<'_>,
    ours: &Overlay,
) -> Result<Merge> {
    let folds = side.folds_names();
    let gone = merge.apply.tombstones();
    let place = Place {
        ws,
        spelled: folds.then(|| real_dir(ws)).transpose()?,
        gone: gone.iter().map(|p| key(folds, p.as_str())).collect(),
    };
    let (now, of_base) = (ours.states(), &side.base.manifest.entries);
    let can_be_restored = |p: &RepoPath| {
        now.get(p)
            .map_or_else(|| of_base.contains_key(p), |state| state.is_some())
    };
    for e in &merge.apply.entries {
        let blob = match &e.kind {
            EntryKind::Added { blob }
            | EntryKind::Untracked { blob }
            | EntryKind::Renamed { blob, .. } => blob,
            EntryKind::Modified { .. } | EntryKind::Deleted => continue,
        };
        if can_be_restored(&e.path) {
            continue;
        }
        let Some(found) = place.in_the_way(&e.path, blob, e.mode)? else {
            continue;
        };
        let (kind, ours_path) = match found {
            InTheWay::File => (MergeConflictKind::Occupied, None),
            InTheWay::OtherCase(p) => (MergeConflictKind::CaseFold, RepoPath::try_from(p).ok()),
        };
        merge.conflicts.push(MergeConflict {
            path: ours_path.clone().unwrap_or_else(|| e.path.clone()),
            kind,
            ours_path,
            theirs_path: Some(e.path.clone()),
            base: None,
            ours: None,
            theirs: Some(blob.clone()),
            hunks: Vec::new(),
        });
    }
    let order = |c: &MergeConflict| (c.path.clone(), c.kind);
    merge.conflicts.sort_by_key(order);
    Ok(merge)
}

/// `p` as a [`RepoPath`] spells it. A volume keeps the spelling that a name was
/// made with, and takes both for the same name.
fn composed(p: &str) -> String {
    let path = RepoPath::try_from(p.to_owned());
    path.map_or_else(|_| p.to_owned(), String::from)
}

/// `p` as a volume compares names.
fn key(folds: bool, p: &str) -> String {
    if folds {
        case_fold_key(p)
    } else {
        p.to_owned()
    }
}

enum InTheWay {
    /// Where the file goes, or where a directory on the way to it has to be.
    File,
    /// This path keeps a directory on the way, whose name differs in case.
    OtherCase(String),
}

/// The parent's workspace, and what the merge takes out of it.
struct Place<'a> {
    ws: &'a Path,
    /// `ws` as the volume spells it. `None` when no two names are one there.
    spelled: Option<PathBuf>,
    gone: BTreeSet<String>,
}

impl Place<'_> {
    fn goes(&self, p: &str) -> bool {
        self.gone.contains(&key(self.spelled.is_some(), p))
    }

    /// What keeps the merge from putting the file `blob` at `path`.
    fn in_the_way(&self, path: &RepoPath, blob: &BlobId, mode: u32) -> Result<Option<InTheWay>> {
        for dir in ancestors(path) {
            match attrs_of(self.ws, &dir) {
                Ok(at) if at.kind == FileKind::Dir => {
                    if let Some(kept) = self.other_case(&dir)? {
                        return Ok(Some(InTheWay::OtherCase(kept)));
                    }
                }
                Ok(_) => return Ok((!self.goes(dir.as_str())).then_some(InTheWay::File)),
                Err(e) if e.code == Code::NoSuchPath => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        let stays = match attrs_of(self.ws, path) {
            Ok(at) if at.kind == FileKind::Dir => self.left_in(path.as_str())?.is_some(),
            Ok(_) => !self.goes(path.as_str()) && !self.has(path, blob, mode)?,
            Err(e) if e.code == Code::NoSuchPath => false,
            Err(e) => return Err(e),
        };
        Ok(stays.then_some(InTheWay::File))
    }

    /// What is left in the directory `dir`, when the volume has it under a
    /// name that differs in case. It keeps that name as long as anything is in
    /// it, and then no path below it is the one the merge has.
    fn other_case(&self, dir: &RepoPath) -> Result<Option<String>> {
        let Some(root) = &self.spelled else {
            return Ok(None);
        };
        let at = real_dir(&self.ws.join(dir.as_str()))?;
        let is = at.strip_prefix(root).ok().and_then(Path::to_str);
        match is.map(composed) {
            Some(is) if is != dir.as_str() => self.left_in(&is),
            _ => Ok(None),
        }
    }

    /// Whether this very file is at `path` already.
    fn has(&self, path: &RepoPath, blob: &BlobId, mode: u32) -> Result<bool> {
        match workspace_side(self.ws, path) {
            Ok(Some((b, m))) if (&b, m) == (blob, mode) => {}
            Ok(_) => return Ok(false),
            // No file, or one that is being written.
            Err(e) if e.code == Code::Busy => return Ok(false),
            Err(e) => return Err(e),
        }
        // A volume that folds names finds it under another one too.
        let (dir, name) = path
            .as_str()
            .rsplit_once('/')
            .unwrap_or(("", path.as_str()));
        Ok(self.names(dir)?.iter().any(|(n, _)| n == name))
    }

    /// A path in the directory `dir` that is there after the merge. One that
    /// is empty now stays itself: it goes only with the last file in it.
    fn left_in(&self, dir: &str) -> Result<Option<String>> {
        let names = self.names(dir)?;
        if names.is_empty() {
            return Ok(Some(dir.to_owned()));
        }
        for (name, is_dir) in names {
            let path = format!("{dir}/{name}");
            let left = if is_dir {
                self.left_in(&path)?
            } else {
                (!self.goes(&path)).then_some(path)
            };
            if left.is_some() {
                return Ok(left);
            }
        }
        Ok(None)
    }

    /// What is in the directory `dir`, and whether each is a directory.
    fn names(&self, dir: &str) -> Result<Vec<(String, bool)>> {
        let at = self.ws.join(dir);
        let entries = fs::read_dir(&at).and_then(|entries| {
            let each = entries.map(|entry| {
                let entry = entry?;
                let name = composed(&entry.file_name().to_string_lossy());
                Ok((name, entry.file_type()?.is_dir()))
            });
            each.collect()
        });
        entries.map_err(|e| classify_io_error(&e, IoSide::Read, &at))
    }
}
