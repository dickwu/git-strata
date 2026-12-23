//! The three-way merge of two workspaces that started from one state
//! (overlay.md, "Three-way merge").
//!
//! `from` is the state both started from, `ours` is the side that is merged
//! into, `theirs` the side that is brought in. All three are overlays of the
//! same base tree, and what counts is the difference to `from`, never the
//! difference to the base: the changes that were already there at the start
//! belong to neither side.
//!
//! A file that one side renamed and the other changed is merged under its new
//! name. Everything that needs a decision is a [`MergeConflict`]; nothing is
//! ever decided by dropping a change. No workspace is written. Content that a
//! merge makes is stored, unless the blobs are [`PreviewBlobs`].
//!
//! [`PreviewBlobs`]: crate::PreviewBlobs

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::case_fold_key;
use strata_gitio::{Hunk, LineCount, Merge3, is_binary, line_changes, line_count, merge3};
use strata_types::{
    BaseGen, BaseManifest, BlobId, Code, EntryKind, ManifestEntry, OverlayEntry, RepoPath,
    StrataError,
};

use crate::classify::{Folds, Raw, classify};
use crate::context::Base;
use crate::hash::hash_bytes;
use crate::lww::{LwwRules, lww_matches};
use crate::overlay::{Overlay, ancestors, entry_blob, entry_from, rp};
use crate::rebase::{
    Blobs, ConflictHunk, Side, corrupt, hunk_detail, merge_mode, read_base, regular, side,
};
use crate::{MERGE_MAX_BYTES, Result};

/// The largest file whose lines [`state_changes`] counts.
const COUNT_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// One state of a workspace: its changes against the base, and where their
/// content is read.
#[derive(Clone, Copy)]
pub struct MergeState<'a> {
    pub overlay: &'a Overlay,
    pub blobs: &'a dyn Blobs,
}

/// What [`merge_states`] works on.
#[derive(Clone, Copy)]
pub struct MergeInput<'a> {
    /// Any generation of the tree all three states are changes of.
    pub base: &'a Base,
    pub from: MergeState<'a>,
    /// Its `blobs` also keep the content the merge makes.
    pub ours: MergeState<'a>,
    pub theirs: MergeState<'a>,
}

/// How names compare, and for which paths the last writer wins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeOptions {
    pub lww: LwwRules,
    /// The repository's core.ignorecase.
    pub ignorecase: bool,
    pub volume_case_sensitive: bool,
}

impl MergeOptions {
    /// The rules in the base's own `.strata/lww`, and its volume.
    pub fn for_base(base: &Base, ignorecase: bool) -> Result<MergeOptions> {
        Ok(MergeOptions {
            lww: LwwRules::load(&base.dir)?,
            ignorecase,
            volume_case_sensitive: strata_apfs::volume_caps(&base.dir)?.case_sensitive,
        })
    }

    fn folds(&self) -> Folds {
        Folds {
            volume_case_sensitive: self.volume_case_sensitive,
            ignorecase: self.ignorecase,
        }
    }
}

/// Why a path needs a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeConflictKind {
    /// Both sides changed the same lines.
    Text,
    /// Both sides added the file, with different content.
    AddAdd,
    /// One side deleted the file, the other changed it.
    DeleteModify,
    /// One side renamed the file, the other deleted it.
    RenameDelete,
    /// One side renamed the file, the other changed it, and the change cannot
    /// follow: the new name is taken, or several files with the same content
    /// were renamed.
    RenameModify,
    /// Both sides renamed the file, to different names.
    RenameRename,
    /// Both sides changed the file, and it is not text.
    Binary,
    /// Both sides changed the file, and it is too large to merge.
    TooLarge,
    /// Both sides changed the path, and a symlink is involved.
    Type,
    /// The path is a file on one side and a directory on the other.
    FileDirectory,
    /// The names differ only in case, which the volume does not tell apart.
    CaseFold,
    /// `ours` has something at the path that no overlay records, such as a
    /// file git ignores. Found by the caller, who sees the workspace.
    Occupied,
}

/// One path that needs a decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    /// Where the file is in `from`, else where both sides have it.
    pub path: RepoPath,
    pub kind: MergeConflictKind,
    /// Where each side has the file; `None` once it is deleted.
    pub ours_path: Option<RepoPath>,
    pub theirs_path: Option<RepoPath>,
    pub base: Option<BlobId>,
    pub ours: Option<BlobId>,
    pub theirs: Option<BlobId>,
    /// `text`: the regions both sides changed. `add_add`: where the two files
    /// differ. A deletion or a rename against a change: what the change did,
    /// with the other side empty.
    pub hunks: Vec<ConflictHunk>,
}

/// What [`merge_states`] came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merge {
    /// The changes `ours` has afterwards, against its own base.
    pub overlay: Overlay,
    /// What makes a copy of `ours` into that: entries against `ours` itself,
    /// for [`project`](crate::project).
    pub apply: Overlay,
    /// Both sides changed these, and the changes went together.
    pub merged: Vec<RepoPath>,
    /// `.strata/lww` paths both sides changed: `theirs` replaces `ours`.
    pub lww: Vec<RepoPath>,
    /// With any of these, `ours` stands at the paths they name, and neither
    /// `overlay` nor `apply` is the merge.
    pub conflicts: Vec<MergeConflict>,
}

/// One path a state has differently from another state of the same base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateChange {
    /// Against the other state: `Renamed` names a file that state had.
    pub entry: OverlayEntry,
    /// `None` when one of the two contents is not text, or when they are too
    /// large or too different to count.
    pub lines: Option<LineCount>,
}

/// A state by path: what an overlay names, else what the base has.
struct View<'a> {
    base: &'a Base,
    changed: BTreeMap<&'a RepoPath, Option<(&'a BlobId, u32)>>,
    untracked: BTreeSet<&'a RepoPath>,
    blobs: &'a dyn Blobs,
}

impl<'a> View<'a> {
    fn new(base: &'a Base, state: &MergeState<'a>) -> Result<View<'a>> {
        let overlay = state.overlay;
        let (at, of) = (&base.r#gen, &overlay.base);
        if (&at.repo, &at.tree) != (&of.repo, &of.tree) {
            let message = "the states to merge are not changes of the same base tree";
            let detail = json!({
                "reason": "base_mismatch",
                "repo": at.repo,
                "tree": at.tree,
                "other": { "repo": of.repo, "tree": of.tree },
            });
            return Err(StrataError::new(Code::InvalidInput, message).with_detail(detail));
        }
        overlay.validate()?;
        overlay.check_base(&base.manifest)?;
        let untracked = overlay.entries.iter();
        let untracked = untracked.filter(|e| matches!(e.kind, EntryKind::Untracked { .. }));
        Ok(View {
            base,
            changed: overlay.states(),
            untracked: untracked.map(|e| &e.path).collect(),
            blobs: state.blobs,
        })
    }

    fn at(&self, p: &RepoPath) -> Side {
        match self.changed.get(p) {
            Some(state) => state.map(|(blob, mode)| (blob.clone(), mode)),
            None => side(&self.base.manifest, p),
        }
    }

    /// The bytes at `p`, a regular file. `None`: more than `max`.
    fn read(&self, p: &RepoPath, max: u64) -> Result<Option<Vec<u8>>> {
        if let Some(Some((blob, _))) = self.changed.get(p) {
            return match self.blobs.read(blob, max) {
                Err(e) if e.code == Code::TooLarge => Ok(None),
                read => read.map(Some),
            };
        }
        let entry = self.base.manifest.entries.get(p);
        if entry.is_none_or(|e| e.size > max) {
            return Ok(None);
        }
        read_base(self.base, p).map(Some)
    }

    /// Whether the index of this state has the file at `p`.
    fn staged(&self, p: &RepoPath) -> bool {
        !self.untracked.contains(p) && self.at(p).is_some()
    }

    /// The whole state as a manifest, for what compares against it.
    fn manifest(&self) -> BaseManifest {
        let mut m = BaseManifest::clone(&self.base.manifest);
        for (p, state) in &self.changed {
            match state {
                Some((blob, mode)) => m.entries.insert(
                    (*p).clone(),
                    ManifestEntry {
                        blob: (*blob).clone(),
                        mode: *mode,
                        // Nothing that takes this manifest looks at a size.
                        size: 0,
                    },
                ),
                None => m.entries.remove(*p),
            };
        }
        m
    }

    /// The differences of this state to `from`, over `paths`.
    fn raw_against<'p>(
        &self,
        from: &BaseManifest,
        paths: impl IntoIterator<Item = &'p RepoPath>,
    ) -> BTreeMap<RepoPath, Raw> {
        let mut raw = BTreeMap::new();
        for p in paths {
            let state = self.at(p);
            if state != side(from, p) {
                raw.insert(p.clone(), raw_of(state, self.staged(p)));
            }
        }
        raw
    }
}

/// What `to` has differently from `from`, by path. Both are changes of
/// `base`'s tree.
pub fn state_changes(
    base: &Base,
    from: MergeState<'_>,
    to: MergeState<'_>,
    opts: &MergeOptions,
) -> Result<Vec<StateChange>> {
    let (from, to) = (View::new(base, &from)?, View::new(base, &to)?);
    let paths = from.changed.keys().chain(to.changed.keys()).copied();
    let paths: BTreeSet<&RepoPath> = paths.collect();
    let was = from.manifest();
    let raw = to.raw_against(&was, paths);
    let entries = classify(&base.r#gen, &was, &raw, opts.folds()).entries;
    let changes = entries.into_iter().map(|entry| {
        let old = entry_from(&entry).unwrap_or(&entry.path);
        let lines = match (text_at(&from, old)?, text_at(&to, &entry.path)?) {
            (Some(was), Some(is)) => line_count(&was, &is),
            _ => None,
        };
        Ok(StateChange { entry, lines })
    });
    changes.collect()
}

/// The content at `p` to count lines in: nothing where no file is, and `None`
/// for a symlink or a file that is too large.
fn text_at(view: &View<'_>, p: &RepoPath) -> Result<Option<Vec<u8>>> {
    match view.at(p) {
        None => Ok(Some(Vec::new())),
        state if regular(&state) => view.read(p, COUNT_MAX_BYTES),
        _ => Ok(None),
    }
}

/// What a state has at `p`: `Some(None)` where no file is, and `None` for a
/// symlink or a file of more than `max` bytes.
pub fn state_content(
    base: &Base,
    state: MergeState<'_>,
    p: &RepoPath,
    max: u64,
) -> Result<Option<Option<Vec<u8>>>> {
    let view = View::new(base, &state)?;
    match view.at(p) {
        None => Ok(Some(None)),
        at if regular(&at) => Ok(view.read(p, max)?.map(Some)),
        _ => Ok(None),
    }
}

/// Where one side has a file of `from` now.
struct Moved {
    to: RepoPath,
    /// No other file with this content was moved, so it is this one.
    certain: bool,
}

/// The files of `from` that a side moved, by their old path.
type Moves = BTreeMap<RepoPath, Moved>;

/// Empty files are left out: that two of them are equal says nothing. So are
/// paths where only the mode is new: no file was moved to them.
fn moves(from: &BaseManifest, raw: BTreeMap<RepoPath, Raw>, folds: Folds) -> Moves {
    let empty = hash_bytes(b"");
    let same_content = |p: &RepoPath, r: &Raw| match r {
        Raw::Absent => false,
        Raw::Present { blob, .. } => from.entries.get(p).is_some_and(|e| e.blob == *blob),
    };
    let raw = raw.into_iter().filter(|(p, r)| !same_content(p, r));
    let raw: BTreeMap<_, _> = raw.collect();
    let mut gone: BTreeMap<&BlobId, u32> = BTreeMap::new();
    let mut here: BTreeMap<&BlobId, u32> = BTreeMap::new();
    for (p, r) in &raw {
        match r {
            Raw::Absent => *gone.entry(&from.entries[p].blob).or_default() += 1,
            Raw::Present { blob, .. } => *here.entry(blob).or_default() += 1,
        }
    }
    let pairs = crate::rename::pair(from, &raw, folds).into_iter();
    let pairs = pairs.filter_map(|(new, old)| {
        let blob = &from.entries[&old].blob;
        if *blob == empty {
            return None;
        }
        let by_name = case_fold_key(new.as_str()) == case_fold_key(old.as_str());
        let certain = by_name || (gone[blob] == 1 && here.get(blob) == Some(&1));
        Some((old, Moved { to: new, certain }))
    });
    pairs.collect()
}

/// Where the three states have one file.
#[derive(Clone, Copy)]
struct At<'p> {
    from: &'p RepoPath,
    ours: &'p RepoPath,
    theirs: &'p RepoPath,
}

enum Outcome {
    /// One side's state, or what both have.
    Take(Side),
    /// Both sides changed it, and this is the merge.
    Merged(Side),
    Conflict(MergeConflictKind, Vec<ConflictHunk>),
}

struct Merger<'a> {
    from: View<'a>,
    ours: View<'a>,
    theirs: View<'a>,
    opts: &'a MergeOptions,
    /// Decided paths, and what `ours` holds there afterwards.
    fin: BTreeMap<RepoPath, Side>,
    /// Paths where `ours` changes to something, and where `theirs` has it.
    brought: BTreeMap<RepoPath, RepoPath>,
    merged: BTreeSet<RepoPath>,
    lww: BTreeSet<RepoPath>,
    conflicts: Vec<MergeConflict>,
}

/// The merge of `theirs` into `ours`.
pub fn merge_states(input: &MergeInput<'_>, opts: &MergeOptions) -> Result<Merge> {
    let base = input.base;
    let mut m = Merger {
        from: View::new(base, &input.from)?,
        ours: View::new(base, &input.ours)?,
        theirs: View::new(base, &input.theirs)?,
        opts,
        fin: BTreeMap::new(),
        brought: BTreeMap::new(),
        merged: BTreeSet::new(),
        lww: BTreeSet::new(),
        conflicts: Vec::new(),
    };
    let named = [&m.from, &m.ours, &m.theirs].into_iter();
    let paths: BTreeSet<RepoPath> = named
        .flat_map(|v| v.changed.keys().map(|p| (*p).clone()))
        .collect();

    let from = m.from.manifest();
    let moved = |to: &View<'_>| moves(&from, to.raw_against(&from, &paths), opts.folds());
    let (ours_moved, theirs_moved) = (moved(&m.ours), moved(&m.theirs));
    let olds: BTreeSet<&RepoPath> = ours_moved.keys().chain(theirs_moved.keys()).collect();
    for old in olds {
        m.renamed(old, &ours_moved, &theirs_moved)?;
    }
    for p in &paths {
        if !m.fin.contains_key(p) {
            m.path(p)?;
        }
    }
    m.collisions();
    m.finish(&input.ours.overlay.base)
}

impl Merger<'_> {
    /// One path that no rename is about.
    fn path(&mut self, p: &RepoPath) -> Result<()> {
        let (from, ours, theirs) = (self.from.at(p), self.ours.at(p), self.theirs.at(p));
        let both = ours != from && theirs != from && ours != theirs;
        if both && lww_matches(&self.opts.lww, p) {
            self.lww.insert(p.clone());
            self.settle(p, p, theirs);
            return Ok(());
        }
        let at = At {
            from: p,
            ours: p,
            theirs: p,
        };
        match self.judge(at)? {
            Outcome::Take(state) => self.settle(p, p, state),
            Outcome::Merged(state) => {
                self.merged.insert(p.clone());
                self.settle(p, p, state);
            }
            Outcome::Conflict(kind, hunks) => self.conflict(kind, at, hunks),
        }
        Ok(())
    }

    /// `old` was moved by one side or by both. When nothing is decided here,
    /// its names are judged as the paths they are.
    fn renamed(&mut self, old: &RepoPath, ours: &Moves, theirs: &Moves) -> Result<()> {
        use MergeConflictKind::{RenameDelete, RenameModify, RenameRename};
        let (by_ours, by_theirs) = (ours.get(old), theirs.get(old));
        let at = At {
            from: old,
            ours: by_ours.map_or(old, |m| &m.to),
            theirs: by_theirs.map_or(old, |m| &m.to),
        };
        // Of several files with one content, each side may have moved another
        // one. Where both came to the same files, that does not matter.
        let agree = |p: &RepoPath| self.ours.at(p) == self.theirs.at(p);
        if [at.from, at.ours, at.theirs].into_iter().all(agree) {
            return Ok(());
        }
        // One side has the file under the new name of the other one as well. That
        // is a copy, unless the side moved another file there.
        let copied =
            |to: &RepoPath, moved: &Moves| agree(to) && moved.values().all(|m| m.to != *to);
        // `still` is the file on the side that did not move it, `taken` what
        // that side has at the new name.
        let (still, moved, taken) = match (by_ours, by_theirs) {
            (Some(a), Some(b)) if a.to == b.to => return self.follow(at, &a.to),
            (Some(a), Some(b)) if copied(&b.to, ours) || copied(&a.to, theirs) => return Ok(()),
            (Some(_), Some(_)) => {
                self.conflict(RenameRename, at, Vec::new());
                return Ok(());
            }
            (Some(a), None) => (self.theirs.at(old), a, self.theirs.at(&a.to)),
            (None, Some(b)) => (self.ours.at(old), b, self.ours.at(&b.to)),
            (None, None) => return Ok(()),
        };
        if still == self.from.at(old) {
            return Ok(());
        }
        if still.is_none() {
            self.conflict(RenameDelete, at, Vec::new());
        } else if moved.certain && taken == self.from.at(&moved.to) {
            self.follow(at, &moved.to)?;
        } else {
            let hunks = self.change_hunks(at)?;
            self.conflict(RenameModify, at, hunks);
        }
        Ok(())
    }

    /// The file is at `new` afterwards, with what both sides made of it.
    fn follow(&mut self, at: At<'_>, new: &RepoPath) -> Result<()> {
        let (state, merged) = match self.judge(at)? {
            Outcome::Conflict(kind, hunks) => {
                self.conflict(kind, at, hunks);
                return Ok(());
            }
            // One side renamed it, and the other changed what is in it.
            Outcome::Take(state) => (state, at.ours != at.theirs),
            Outcome::Merged(state) => (state, true),
        };
        if merged {
            self.merged.insert(new.clone());
        }
        self.settle(new, at.theirs, state);
        self.fin.insert(at.from.clone(), None);
        Ok(())
    }

    fn settle(&mut self, p: &RepoPath, theirs: &RepoPath, state: Side) {
        if state.is_some() && state != self.ours.at(p) {
            self.brought.insert(p.clone(), theirs.clone());
        }
        self.fin.insert(p.clone(), state);
    }

    fn judge(&self, at: At<'_>) -> Result<Outcome> {
        use MergeConflictKind::{AddAdd, Binary, DeleteModify, Text, TooLarge, Type};
        let from = self.from.at(at.from);
        let (ours, theirs) = (self.ours.at(at.ours), self.theirs.at(at.theirs));
        if ours == theirs || theirs == from {
            return Ok(Outcome::Take(ours));
        }
        if ours == from {
            return Ok(Outcome::Take(theirs));
        }
        let (Some((o, o_mode)), Some((t, t_mode))) = (&ours, &theirs) else {
            return Ok(Outcome::Conflict(DeleteModify, self.change_hunks(at)?));
        };
        if !regular(&ours) || !regular(&theirs) || (from.is_some() && !regular(&from)) {
            return Ok(Outcome::Conflict(Type, Vec::new()));
        }
        let mode = merge_mode(&from, *o_mode, *t_mode);
        let was = from.as_ref().map(|(blob, _)| blob);
        let content = if o == t || was == Some(t) {
            Some(o)
        } else if was == Some(o) {
            Some(t)
        } else {
            None
        };
        if let Some(blob) = content {
            return Ok(Outcome::Merged(Some((blob.clone(), mode))));
        }
        let base = match &from {
            Some(_) => self.from.read(at.from, MERGE_MAX_BYTES)?,
            None => Some(Vec::new()),
        };
        let (Some(base), Some(our_bytes), Some(their_bytes)) = (
            base,
            self.ours.read(at.ours, MERGE_MAX_BYTES)?,
            self.theirs.read(at.theirs, MERGE_MAX_BYTES)?,
        ) else {
            return Ok(Outcome::Conflict(TooLarge, Vec::new()));
        };
        if is_binary(&base) || is_binary(&our_bytes) || is_binary(&their_bytes) {
            return Ok(Outcome::Conflict(Binary, Vec::new()));
        }
        Ok(match merge3(&base, &our_bytes, &their_bytes) {
            Merge3::Clean(bytes) => {
                let id = hash_bytes(&bytes);
                if id != *o && id != *t {
                    self.ours.blobs.put(&bytes)?;
                }
                Outcome::Merged(Some((id, mode)))
            }
            Merge3::Conflict(hunks) => {
                let regions = || hunks.iter().map(hunk_detail).collect();
                match from {
                    Some(_) => Outcome::Conflict(Text, regions()),
                    None => {
                        let differ = differences(&our_bytes, &their_bytes);
                        Outcome::Conflict(AddAdd, differ.unwrap_or_else(regions))
                    }
                }
            }
        })
    }

    /// What the side that changed the file did to it. Empty when it is not
    /// text, or too much to look at.
    fn change_hunks(&self, at: At<'_>) -> Result<Vec<ConflictHunk>> {
        let from = self.from.at(at.from);
        let ours = self.ours.at(at.ours);
        let by_ours = ours.is_some() && ours != from;
        let (view, path) = if by_ours {
            (&self.ours, at.ours)
        } else {
            (&self.theirs, at.theirs)
        };
        if !regular(&from) || !regular(&view.at(path)) {
            return Ok(Vec::new());
        }
        let was = self.from.read(at.from, MERGE_MAX_BYTES)?;
        let (Some(was), Some(is)) = (was, view.read(path, MERGE_MAX_BYTES)?) else {
            return Ok(Vec::new());
        };
        let changes = line_changes(&was, &is).unwrap_or_default().into_iter();
        let hunks = changes.map(|c| {
            let (changed, other) = ((c.new_start, c.new), (0, Vec::new()));
            let (ours, theirs) = if by_ours {
                (changed, other)
            } else {
                (other, changed)
            };
            hunk_detail(&Hunk {
                base_start: c.old_start,
                ours_start: ours.0,
                theirs_start: theirs.0,
                base: c.old,
                ours: ours.1,
                theirs: theirs.1,
            })
        });
        Ok(hunks.collect())
    }

    /// `ours` keeps what it has at every path the conflict names.
    fn conflict(&mut self, kind: MergeConflictKind, at: At<'_>, hunks: Vec<ConflictHunk>) {
        for p in [at.from, at.ours, at.theirs] {
            self.fin.insert(p.clone(), self.ours.at(p));
        }
        let (ours, theirs) = (self.ours.at(at.ours), self.theirs.at(at.theirs));
        self.conflicts.push(MergeConflict {
            path: at.from.clone(),
            kind,
            ours_path: ours.is_some().then(|| at.ours.clone()),
            theirs_path: theirs.is_some().then(|| at.theirs.clone()),
            base: blob_of(self.from.at(at.from)),
            ours: blob_of(ours),
            theirs: blob_of(theirs),
            hunks,
        });
    }

    /// Paths that are fine one by one, and cannot be on the volume together.
    fn collisions(&mut self) {
        let base = self.ours.base.manifest.entries.keys();
        let kept = base.filter(|p| !self.fin.contains_key(*p));
        let set = self.fin.iter().filter(|(_, state)| state.is_some());
        let live = kept.chain(set.map(|(p, _)| p)).map(|p| p.as_str());
        let live: BTreeSet<&str> = live.collect();
        let new = self.brought.keys().filter(|p| self.ours.at(p).is_none());
        let new: Vec<&RepoPath> = new.collect();

        let mut found: BTreeMap<RepoPath, (RepoPath, MergeConflictKind)> = BTreeMap::new();
        for p in &new {
            let below = format!("{p}/");
            let above = ancestors(p.as_str()).find(|a| live.contains(a));
            let inside = live.range(below.as_str()..).next().copied();
            if let Some(q) = above.or(inside.filter(|q| q.starts_with(&below))) {
                found.insert((*p).clone(), (rp(q), MergeConflictKind::FileDirectory));
            }
        }
        if !self.opts.volume_case_sensitive && !new.is_empty() {
            // Every name a new path needs, folded, with the path that needs it.
            let mut wanted: BTreeMap<String, (&str, &RepoPath)> = BTreeMap::new();
            for p in &new {
                for name in names(p.as_str()) {
                    wanted.entry(case_fold_key(name)).or_insert((name, p));
                }
            }
            for p in &live {
                for name in names(p) {
                    let Some((want, by)) = wanted.get(&case_fold_key(name)) else {
                        continue;
                    };
                    if *want != name && !found.contains_key(*by) {
                        found.insert((*by).clone(), (rp(p), MergeConflictKind::CaseFold));
                    }
                }
            }
        }
        for (theirs, (ours, kind)) in found {
            // A path that already needs a decision is named once.
            if self.is_named(&theirs) || self.is_named(&ours) {
                continue;
            }
            self.fin.insert(theirs.clone(), None);
            self.conflicts.push(MergeConflict {
                path: ours.clone(),
                kind,
                base: blob_of(self.from.at(&ours)),
                ours: blob_of(self.ours.at(&ours)),
                theirs: blob_of(self.theirs.at(&theirs)),
                ours_path: Some(ours),
                theirs_path: Some(theirs),
                hunks: Vec::new(),
            });
        }
    }

    fn is_named(&self, p: &RepoPath) -> bool {
        self.conflicts.iter().any(|c| {
            let paths = [Some(&c.path), c.ours_path.as_ref(), c.theirs_path.as_ref()];
            paths.contains(&Some(p))
        })
    }

    /// Whether the index has the file at `p` afterwards: it has it now, or it
    /// did where `p` comes from.
    fn staged(&self, p: &RepoPath) -> bool {
        let brought = self.brought.get(p).is_some_and(|from| from == p);
        self.ours.staged(p) || (brought && self.theirs.staged(p))
    }

    fn finish(mut self, onto: &BaseGen) -> Result<Merge> {
        let changes = |of: &BaseManifest| {
            let differ = self.fin.iter().filter(|(p, state)| side(of, p) != **state);
            let raw = differ.map(|(p, state)| (p.clone(), raw_of(state.clone(), self.staged(p))));
            classify(onto, of, &raw.collect(), self.opts.folds())
        };
        let overlay = changes(&self.ours.base.manifest);
        let apply = changes(&self.ours.manifest());
        self.keep_content(&apply)?;
        let order = |c: &MergeConflict| (c.path.clone(), c.kind);
        self.conflicts.sort_by_key(order);
        Ok(Merge {
            overlay,
            apply,
            merged: self.merged.into_iter().collect(),
            lww: self.lww.into_iter().collect(),
            conflicts: self.conflicts,
        })
    }

    /// Everything `apply` writes has to be in the store. A side that went back
    /// to what the base has names content that so far is only a file there.
    fn keep_content(&self, apply: &Overlay) -> Result<()> {
        let sides = [&self.from, &self.ours, &self.theirs].into_iter();
        let stored = sides.flat_map(|v| v.changed.values().flatten().map(|(blob, _)| *blob));
        let stored: BTreeSet<&BlobId> = stored.collect();
        let base = self.ours.base;
        for e in &apply.entries {
            let Some(blob) = entry_blob(e).filter(|b| !stored.contains(b)) else {
                continue;
            };
            let names = [Some(&e.path), self.brought.get(&e.path)];
            let has = |p: &&RepoPath| side(&base.manifest, p).is_some_and(|(b, _)| b == *blob);
            let Some(p) = names.into_iter().flatten().find(has) else {
                continue;
            };
            let got = self.ours.blobs.put_base(&base.dir, p)?;
            if got != *blob {
                let why = "differs from the manifest";
                return Err(corrupt(base, p, blob, Some(&got), why));
            }
        }
        Ok(())
    }
}

fn blob_of(state: Side) -> Option<BlobId> {
    state.map(|(blob, _)| blob)
}

/// `state` as a difference. `staged`: the index has the file.
fn raw_of(state: Side, staged: bool) -> Raw {
    match state {
        None => Raw::Absent,
        Some((blob, mode)) => Raw::Present { blob, mode, staged },
    }
}

/// The path itself and every directory it is in.
fn names(p: &str) -> impl Iterator<Item = &str> {
    ancestors(p).chain([p])
}

/// Where two files that share no ancestor differ. `None`: too much to say.
fn differences(ours: &[u8], theirs: &[u8]) -> Option<Vec<ConflictHunk>> {
    let hunks = line_changes(ours, theirs)?.into_iter().map(|c| {
        hunk_detail(&Hunk {
            base_start: 0,
            ours_start: c.old_start,
            theirs_start: c.new_start,
            base: Vec::new(),
            ours: c.old,
            theirs: c.new,
        })
    });
    Some(hunks.collect())
}
