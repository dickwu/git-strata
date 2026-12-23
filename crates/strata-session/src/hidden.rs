//! Files a session still has on disk that no scan of it lists any more
//! (session.md, "Merging a fork").
//!
//! A scan lists what the base has, what the index names, and what git does not
//! ignore. A file that is in neither of the first two leaves that list without
//! being deleted: a new ignore rule covers it, its directory became a
//! repository of its own, or the index lost it. Whether a session deleted what
//! it started with is therefore for the disk to say.

use std::collections::BTreeSet;
use std::path::Path;

use strata_apfs::{FileKind, attrs_of, case_fold_key};
use strata_overlay::{Base, Overlay, workspace_side};
use strata_types::{BlobId, Code, EntryKind, OverlayEntry, RepoPath, Uncaptured, UncapturedKind};

use crate::Result;

/// A file of an earlier state that is still there, and no longer listed.
pub(crate) struct Hidden {
    /// The file as it was.
    pub(crate) entry: OverlayEntry,
    /// Whether it still is that.
    same: bool,
}

/// The files of `was` that the workspace `ws` still has although `now`, a scan
/// of it, does not list them. Both are changes of `base`'s tree.
pub(crate) fn hidden(ws: &Path, base: &Base, was: &Overlay, now: &Overlay) -> Result<Vec<Hidden>> {
    let of_base = &base.manifest.entries;
    let (was, now) = (was.states(), now.states());
    let mut found = Vec::new();
    for (path, state) in was {
        let Some((blob, mode)) = state else {
            continue;
        };
        if now.contains_key(path) || of_base.contains_key(path) {
            continue;
        }
        if let Some(same) = still_is(ws, path, blob, mode)? {
            let kind = EntryKind::Untracked { blob: blob.clone() };
            let path = path.clone();
            let entry = OverlayEntry { path, kind, mode };
            found.push(Hidden { entry, same });
        }
    }
    if found.is_empty() || strata_apfs::volume_caps(ws)?.case_sensitive {
        return Ok(found);
    }
    // A file that got the same name in another case answers to both.
    let is_there = |p: &&RepoPath| !matches!(now.get(*p), Some(None));
    let listed = of_base.keys().chain(now.keys().copied()).filter(is_there);
    let listed: BTreeSet<String> = listed.map(|p| case_fold_key(p.as_str())).collect();
    found.retain(|h| !listed.contains(&case_fold_key(h.entry.path.as_str())));
    Ok(found)
}

/// Whether the file at `path` is the one of before. `None`: there is no file.
fn still_is(ws: &Path, path: &RepoPath, blob: &BlobId, mode: u32) -> Result<Option<bool>> {
    match attrs_of(ws, path) {
        Ok(at) if matches!(at.kind, FileKind::File | FileKind::Symlink { .. }) => {}
        Ok(_) => return Ok(None),
        Err(e) if matches!(e.code, Code::NoSuchPath | Code::NotDirectory) => return Ok(None),
        Err(e) => return Err(e),
    }
    match workspace_side(ws, path) {
        Ok(is) => Ok(is.map(|(b, m)| (&b, m) == (blob, mode))),
        // Something is writing to it.
        Err(e) if e.code == Code::Busy => Ok(Some(false)),
        Err(e) => Err(e),
    }
}

/// `now` with the [`hidden`] files of `was`, as they were. Named beside it are
/// those that changed since: what they hold is in no checkpoint.
pub(crate) fn add_hidden(
    ws: &Path,
    base: &Base,
    was: &Overlay,
    now: Overlay,
) -> Result<(Overlay, Option<Uncaptured>)> {
    let files = hidden(ws, base, was, &now)?;
    let changed = files.iter().filter(|h| !h.same);
    let changed = changed.map(|h| h.entry.path.clone());
    let changed = Uncaptured::of(UncapturedKind::Hidden, changed);
    let entries = files.into_iter().map(|h| h.entry);
    let all = sorted(now.base, now.entries.into_iter().chain(entries));
    Ok((all, changed))
}

/// `state` without the new files at `paths`. A file of the base that became
/// one of them stays gone.
pub(crate) fn without(state: &Overlay, paths: &BTreeSet<&RepoPath>) -> Overlay {
    let entries = state.entries.iter().filter_map(|e| match &e.kind {
        _ if !paths.contains(&e.path) => Some(e.clone()),
        EntryKind::Renamed { from, .. } => Some(OverlayEntry {
            path: from.clone(),
            kind: EntryKind::Deleted,
            mode: 0,
        }),
        _ => None,
    });
    sorted(state.base.clone(), entries)
}

fn sorted(base: strata_types::BaseGen, entries: impl Iterator<Item = OverlayEntry>) -> Overlay {
    let mut entries: Vec<OverlayEntry> = entries.collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Overlay { base, entries }
}
