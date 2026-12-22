//! What a workspace gives to a publish, compared by its effect: at each path a
//! file with its git mode and its content, or nothing. Checkpoint numbers,
//! entry kinds, rename pairing and paths nobody selected do not count, so a
//! new checkpoint of the same content is no difference. Nor does the base the
//! workspace stands on: the daemon moves an idle one onto a newer main by
//! itself, and what such a move does to a path is no edit.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use strata_types::{
    BaseManifest, BlobId, Checkpoint, Code, EntryKind, OverlayEntry, PlanBatch, PlanContent,
    PlanFile, PlanFileKind, PlanLanded, RepoName, RepoPath, SessionId, StrataError, TreeOid,
};

use super::Scan;
use crate::stage::{at_or_under, git_mode, hits};
use crate::{Ctx, Result};

/// How many paths a refusal lists.
const LISTED: usize = 20;

/// `None`: nothing is there.
type Effects = BTreeMap<RepoPath, Option<PlanContent>>;

fn content(e: &OverlayEntry) -> Option<PlanContent> {
    let blob = match &e.kind {
        EntryKind::Deleted => return None,
        EntryKind::Added { blob }
        | EntryKind::Modified { blob }
        | EntryKind::Untracked { blob }
        | EntryKind::Renamed { blob, .. } => blob.clone(),
    };
    let mode = git_mode(e.mode);
    Some(PlanContent { mode, blob })
}

/// Everything `entries` do. The old path of a rename is a deletion unless it
/// is an entry of its own.
fn of_entries(entries: &[OverlayEntry]) -> Effects {
    let renamed = entries.iter().filter_map(|e| match &e.kind {
        EntryKind::Renamed { from, .. } => Some((from.clone(), None)),
        _ => None,
    });
    let own = entries.iter().map(|e| (e.path.clone(), content(e)));
    renamed.chain(own).collect()
}

/// What `selectors` stand for in `cp`, by path.
pub fn files(cp: &Checkpoint, selectors: &[RepoPath]) -> Vec<PlanFile> {
    let own: BTreeSet<&RepoPath> = cp.entries.iter().map(|e| &e.path).collect();
    let picked = selectors.iter().flat_map(|p| hits(cp, p.as_str()));
    let picked: BTreeSet<usize> = picked.collect();
    let mut out: BTreeMap<RepoPath, PlanFile> = BTreeMap::new();
    for e in picked.into_iter().map(|i| &cp.entries[i]) {
        let (kind, from) = match &e.kind {
            EntryKind::Added { .. } | EntryKind::Untracked { .. } => (PlanFileKind::Added, None),
            EntryKind::Modified { .. } => (PlanFileKind::Modified, None),
            EntryKind::Deleted => (PlanFileKind::Deleted, None),
            EntryKind::Renamed { from, .. } => (PlanFileKind::Renamed, Some(from.clone())),
        };
        if let Some(from) = from.clone().filter(|from| !own.contains(from)) {
            let gone = PlanFile {
                path: from.clone(),
                kind: PlanFileKind::Deleted,
                from: None,
                content: None,
            };
            out.insert(from, gone);
        }
        let file = PlanFile {
            path: e.path.clone(),
            kind,
            from,
            content: content(e),
        };
        out.insert(e.path.clone(), file);
    }
    out.into_values().collect()
}

/// What a plan pinned of one repo, or is about to.
pub(super) struct Pinned<'a> {
    pub batches: &'a [PlanBatch],
    pub landed: &'a [PlanLanded],
    /// The candidate; none where all that was asked for had landed.
    pub tree: Option<&'a TreeOid>,
}

impl<'a> Pinned<'a> {
    /// `session`'s parts in `repo`. Where two pin a path the last one counts:
    /// a batch before a landed selector, a later checkpoint before an earlier.
    fn of(&self, repo: &RepoName, session: &SessionId) -> Vec<Part<'a>> {
        let own = self.batches.iter().filter(|b| b.session == *session);
        let mut own: Vec<&PlanBatch> = own.collect();
        own.sort_by_key(|b| b.checkpoint);
        let landed = self.landed.iter();
        let landed = landed.filter(|l| l.repo == *repo && l.session == *session);
        let mut landed: Vec<&PlanLanded> = landed.collect();
        landed.sort_by_key(|l| l.checkpoint);
        let own = own.into_iter().map(Part::Batch);
        landed.into_iter().map(Part::Landed).chain(own).collect()
    }
}

/// One batch, or one selector whose content had landed.
#[derive(Clone, Copy)]
enum Part<'a> {
    Batch(&'a PlanBatch),
    Landed(&'a PlanLanded),
}

impl<'a> Part<'a> {
    fn selectors(self) -> &'a [RepoPath] {
        match self {
            Part::Batch(b) => &b.paths,
            Part::Landed(l) => std::slice::from_ref(&l.path),
        }
    }

    fn files(self) -> &'a [PlanFile] {
        match self {
            Part::Batch(b) => &b.files,
            Part::Landed(l) => &l.files,
        }
    }

    /// The base the files were a difference from.
    fn base(self, ctx: &Ctx) -> Result<TreeOid> {
        Ok(match self {
            Part::Batch(b) => b.base.tree.clone(),
            Part::Landed(l) => ctx.store.checkpoint(&l.session, l.checkpoint)?.base.tree,
        })
    }
}

/// The paths of `session`'s workspace of `ctx.repo` that are no longer what was
/// pinned, or that are new under one of its selectors. The caller holds the
/// session's queue place.
pub(super) fn changed(
    ctx: &Ctx,
    session: &SessionId,
    pinned: &Pinned,
    scan: Scan,
) -> Result<BTreeSet<RepoPath>> {
    let parts = pinned.of(ctx.repo, session);
    let selectors: Vec<&RepoPath> = parts.iter().flat_map(|p| p.selectors()).collect();
    let files = parts.iter().enumerate();
    let files = files.flat_map(|(i, p)| p.files().iter().map(move |f| (&f.path, (i, f))));
    let files: BTreeMap<&RepoPath, (usize, &PlanFile)> = files.collect();
    let was: Effects = files
        .values()
        .map(|(_, f)| (f.path.clone(), f.content.clone()))
        .collect();
    let now = scan(session, ctx.repo)?;
    let effects = of_entries(&now.entries);
    let mut paths = differing(&was, &effects, &selectors);
    if paths.is_empty() {
        return Ok(paths);
    }
    let moves: Result<Vec<Option<Move>>> = parts
        .iter()
        .map(|part| Move::between(ctx, part.base(ctx)?, &now.base.tree))
        .collect();
    let moves = moves?;
    for (path, (i, file)) in files {
        if paths.contains(path)
            && let Some(moved) = &moves[i]
            && moved.explains(ctx, parts[i], file, effects.get(path), pinned.tree)?
        {
            paths.remove(path);
        }
    }
    Ok(paths)
}

/// The base a workspace stood on when its files were pinned, and the one it
/// stands on now.
struct Move {
    from: BaseManifest,
    to: BaseManifest,
}

impl Move {
    /// `None` when it stands where it stood: every difference is an edit.
    fn between(ctx: &Ctx, from: TreeOid, to: &TreeOid) -> Result<Option<Move>> {
        if from == *to {
            return Ok(None);
        }
        let load = |tree: &TreeOid| {
            ctx.store.manifest(ctx.repo, tree)?.ok_or_else(|| {
                StrataError::new(Code::Corrupt, "a workspace base has no manifest")
                    .with_detail(json!({ "repo": ctx.repo, "tree": tree }))
            })
        };
        let (from, to) = (load(&from)?, load(to)?);
        Ok(Some(Move { from, to }))
    }

    /// Whether the move alone makes `file` differ from what was pinned. It
    /// leaves a path alone that main did not change in between. One that main
    /// changed too is the workspace's own no longer once both hold the same,
    /// and is merged before that, which is what the candidate has as well.
    fn explains(
        &self,
        ctx: &Ctx,
        part: Part,
        file: &PlanFile,
        now: Option<&Option<PlanContent>>,
        candidate: Option<&TreeOid>,
    ) -> Result<bool> {
        let on_main = in_base(&self.to, &file.path);
        if in_base(&self.from, &file.path) == on_main {
            return Ok(false);
        }
        match (part, now) {
            // Nothing of the session's own is there, whatever main made of it.
            (Part::Landed(_), now) => Ok(now.is_none()),
            (Part::Batch(_), None) if on_main == file.content => Ok(true),
            (Part::Batch(_), now) => match candidate {
                Some(tree) => Ok(*now.unwrap_or(&on_main) == in_tree(ctx, tree, &file.path)?),
                None => Ok(false),
            },
        }
    }
}

fn in_base(base: &BaseManifest, path: &RepoPath) -> Option<PlanContent> {
    base.entries.get(path).map(|e| PlanContent {
        mode: git_mode(e.mode),
        blob: e.blob.clone(),
    })
}

fn in_tree(ctx: &Ctx, tree: &TreeOid, path: &RepoPath) -> Result<Option<PlanContent>> {
    let items = ctx.git.tree_items(tree, std::slice::from_ref(path))?;
    let Some(item) = items.get(path.as_str()).filter(|i| i.kind == "blob") else {
        return Ok(None);
    };
    let hash = blake3::hash(&ctx.git.object_bytes(&item.oid)?);
    let blob = BlobId::try_from(hash.to_hex().to_string())?;
    let mode = git_mode(item.mode);
    Ok(Some(PlanContent { mode, blob }))
}

/// `{count, paths}` of a refusal, the first paths only.
pub(super) fn listed(paths: &BTreeSet<RepoPath>) -> Value {
    let first: Vec<&RepoPath> = paths.iter().take(LISTED).collect();
    json!({ "count": paths.len(), "paths": first })
}

/// The paths where `now` is not what was pinned: one of the pinned paths does
/// something else, or something new is at or below a selector.
fn differing(pinned: &Effects, now: &Effects, selectors: &[&RepoPath]) -> BTreeSet<RepoPath> {
    let selected = |p: &RepoPath| {
        selectors
            .iter()
            .any(|s| at_or_under(p.as_str(), s.as_str()))
    };
    let changed = pinned.iter().filter(|(p, c)| now.get(*p) != Some(c));
    let new = now
        .keys()
        .filter(|p| !pinned.contains_key(*p) && selected(p));
    changed.map(|(p, _)| p).chain(new).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rp(s: &str) -> RepoPath {
        RepoPath::try_from(s.to_owned()).unwrap()
    }

    fn blob(c: char) -> BlobId {
        BlobId::try_from(c.to_string().repeat(64)).unwrap()
    }

    fn entry(path: &str, mode: u32, kind: EntryKind) -> OverlayEntry {
        let path = rp(path);
        OverlayEntry { path, mode, kind }
    }

    fn added(path: &str, c: char) -> OverlayEntry {
        entry(path, 0o100644, EntryKind::Added { blob: blob(c) })
    }

    fn names(paths: BTreeSet<RepoPath>) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn how_an_entry_is_told_does_not_count() {
        let from = rp("old");
        let renamed = [entry(
            "new",
            0o100644,
            EntryKind::Renamed {
                from,
                blob: blob('a'),
            },
        )];
        let apart = [
            entry("new", 0o100600, EntryKind::Untracked { blob: blob('a') }),
            entry("old", 0, EntryKind::Deleted),
        ];
        assert_eq!(of_entries(&renamed), of_entries(&apart));

        // A file that is there again under the old name is no deletion.
        let mut refilled = renamed.to_vec();
        refilled.push(added("old", 'b'));
        assert!(of_entries(&refilled)[&rp("old")].is_some());
    }

    #[test]
    fn a_difference_is_a_pinned_path_or_something_new_under_a_selector() {
        let pinned = of_entries(&[added("src/a", 'a'), added("src/b", 'b')]);
        let now = of_entries(&[
            added("src/a", 'a'),
            added("src/c", 'c'),
            added("srcs", 'd'),
            added("other", 'e'),
        ]);
        let src = rp("src");
        assert_eq!(names(differing(&pinned, &now, &[&src])), ["src/b", "src/c"]);
        let both = (rp("src/a"), rp("src/b"));
        let selectors = [&both.0, &both.1];
        assert_eq!(names(differing(&pinned, &now, &selectors)), ["src/b"]);

        let exec = entry("src/a", 0o100755, EntryKind::Modified { blob: blob('a') });
        let now = of_entries(&[exec, added("src/b", 'b')]);
        assert_eq!(names(differing(&pinned, &now, &[&src])), ["src/a"]);
        assert!(differing(&pinned, &pinned, &[&src]).is_empty());
    }
}
