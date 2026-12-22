//! What changed between two versions of a repo (overlay.md "Recorded
//! versions"), each rebuilt from its own base and overlay. The two overlays
//! are never compared with each other: on different bases one entry means two
//! different changes, and a path only upstream touched has no entry at all.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use strata_gitio::{LineDiff, is_binary, line_diff};
use strata_store::Store;
use strata_types::{BaseManifest, BlobId, ManifestEntry, RepoPath, TreeOid};

use crate::Result;
use crate::classify::{Folds, Raw};
use crate::context::under;
use crate::overlay::{MODE_LINK, entry_from};
use crate::rename::pair;
use crate::restore::Content;
use crate::version::{Gone, Kept, Reader, Version, at_or_under, no_such_path};

/// What one diff may cost: a byte read or a search step is 1. A bound on
/// time, for content no other limit catches.
const WORK_TOTAL: u64 = 1_000_000_000;
/// What finding the changed lines of one file may cost.
const WORK_PER_FILE: u64 = 50_000_000;

/// How much of a diff to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffLimits {
    /// Changed files described.
    pub files: usize,
    /// The largest file, on either side, whose lines are compared.
    pub file_bytes: u64,
    /// Hunk text in the whole result.
    pub text_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed { from: RepoPath },
}

/// The file on one side of a change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileSide {
    pub blob: BlobId,
    pub mode: u32,
    /// `None`: its bytes are no longer kept.
    pub size: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileChange {
    /// The new path; the old one when the file was deleted.
    pub path: RepoPath,
    #[serde(flatten)]
    pub kind: ChangeKind,
    pub old: Option<FileSide>,
    pub new: Option<FileSide>,
    pub content: ContentChange,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentChange {
    /// The same bytes: only the path or the mode changed.
    Same,
    Text {
        hunks: Vec<TextHunk>,
        /// Lines added and removed in the whole file, shown or not.
        added: usize,
        removed: usize,
        /// Hunks after the shown ones that `DiffLimits::text_bytes` cut.
        omitted_hunks: usize,
        /// Bytes that are not UTF-8 are shown as U+FFFD.
        lossy: bool,
    },
    Binary,
    /// A side is a symlink: its target there, `None` for a side that is not.
    Symlink {
        old: Option<String>,
        new: Option<String>,
    },
    /// A limit kept the content out.
    Omitted {
        reason: CutReason,
    },
    /// Nothing can show the content any more: why, per side.
    Unavailable {
        old: Option<Gone>,
        new: Option<Gone>,
    },
}

/// One hunk, numbered as in a unified diff's `@@` header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TextHunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    /// Its lines behind ` `, `-` or `+`.
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CutReason {
    /// More changed files follow than `DiffLimits::files`.
    FileLimit,
    /// A side is larger than `DiffLimits::file_bytes`.
    FileTooLarge,
    /// The hunk text reached `DiffLimits::text_bytes`.
    TextLimit,
    /// Comparing the lines would take too long.
    WorkLimit,
}

/// What one limit kept out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Cut {
    pub reason: CutReason,
    /// Files it hid (`FileLimit`) or cut the content of.
    pub count: usize,
    /// The limit that was in force; `None` for the fixed bound on work.
    pub limit: Option<u64>,
}

/// Every changed file that matches the paths, shown or not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DiffTotals {
    pub files: usize,
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    pub renamed: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionDiff {
    pub totals: DiffTotals,
    /// Ascending by path.
    pub files: Vec<FileChange>,
    /// `truncation` is not empty.
    pub truncated: bool,
    pub truncation: Vec<Cut>,
    /// How many files to skip to go on after this result.
    pub next: Option<usize>,
}

/// The changes from `old` to `new` at `paths` or under them (none given:
/// everywhere), after the first `skip`. `NoSuchPath`: neither version has
/// anything at one of `paths`.
pub fn diff_versions(
    store: &Store,
    old: &Version,
    new: &Version,
    paths: &[RepoPath],
    skip: usize,
    limits: &DiffLimits,
) -> Result<VersionDiff> {
    let (a, b) = (old.reader(store), new.reader(store));
    let mut changes = changes(old, new, &a, &b);
    if !paths.is_empty() {
        let names: BTreeSet<&str> = a.names().union(&b.names()).copied().collect();
        if let Some(p) = paths
            .iter()
            .find(|p| at_or_under(&names, p.as_str()).next().is_none())
        {
            return Err(no_such_path(p, "either version"));
        }
        changes.retain(|c| paths.iter().any(|p| c.touches(p)));
    }
    let mut budget = Budget {
        file_bytes: limits.file_bytes,
        text: limits.text_bytes,
        work: WORK_TOTAL,
    };
    let files = changes
        .iter()
        .skip(skip)
        .take(limits.files)
        .map(|c| describe(&a, &b, c, &mut budget))
        .collect::<Result<Vec<FileChange>>>()?;
    let shown = skip + files.len();
    let left = changes.len().saturating_sub(shown);
    let truncation = cuts(&files, left, limits);
    Ok(VersionDiff {
        totals: totals(&changes),
        files,
        truncated: !truncation.is_empty(),
        truncation,
        next: (left > 0).then_some(shown),
    })
}

/// One path that differs, before its bytes are looked at.
struct Change<'v> {
    path: &'v RepoPath,
    /// `path`, or the path the file was renamed from.
    old_path: &'v RepoPath,
    old: Content,
    new: Content,
}

impl Change<'_> {
    fn kind(&self) -> ChangeKind {
        match (&self.old, &self.new) {
            (None, _) => ChangeKind::Added,
            (_, None) => ChangeKind::Deleted,
            _ if self.old_path != self.path => ChangeKind::Renamed {
                from: self.old_path.clone(),
            },
            _ => ChangeKind::Modified,
        }
    }

    fn touches(&self, p: &RepoPath) -> bool {
        under(self.path.as_str(), p.as_str()) || under(self.old_path.as_str(), p.as_str())
    }
}

/// Every difference, ascending by path, with renames paired.
fn changes<'v>(
    old: &'v Version,
    new: &'v Version,
    a: &Reader<'v>,
    b: &Reader<'v>,
) -> Vec<Change<'v>> {
    let differing: Differing = candidates(old, new)
        .into_iter()
        .map(|p| (p, (a.content(p), b.content(p))))
        .filter(|(_, (x, y))| x != y)
        .collect();
    let renamed = renames(a, b, &old.base.r#gen.tree, &differing);
    let sources: BTreeSet<&RepoPath> = renamed.values().copied().collect();
    differing
        .iter()
        .filter(|(p, _)| !sources.contains(*p))
        .map(|(p, (_, now))| {
            let old_path = renamed.get(p).copied().unwrap_or(p);
            Change {
                path: p,
                old_path,
                old: differing[old_path].0.clone(),
                new: now.clone(),
            }
        })
        .collect()
}

/// A path → its content in the old and the new version, where they differ.
type Differing<'v> = BTreeMap<&'v RepoPath, (Content, Content)>;

/// Every path that can differ: those an overlay names, and those the two
/// bases do not hold alike.
fn candidates<'v>(old: &'v Version, new: &'v Version) -> BTreeSet<&'v RepoPath> {
    let named = |v: &'v Version| {
        let entries = v.overlay.entries.iter();
        entries.flat_map(|e| std::iter::once(&e.path).chain(entry_from(e)))
    };
    let mut out: BTreeSet<&RepoPath> = named(old).chain(named(new)).collect();
    if old.base.r#gen.tree != new.base.r#gen.tree {
        let (a, b) = (&old.base.manifest.entries, &new.base.manifest.entries);
        out.extend(
            a.iter()
                .filter(|(p, e)| b.get(*p) != Some(*e))
                .map(|(p, _)| p),
        );
        out.extend(b.keys().filter(|p| !a.contains_key(*p)));
    }
    out
}

/// New path → the old path the file moved from.
fn renames<'v>(
    old: &Reader<'v>,
    new: &Reader<'v>,
    old_tree: &TreeOid,
    differing: &Differing<'v>,
) -> BTreeMap<&'v RepoPath, &'v RepoPath> {
    // 1. One base path under two names, as the overlays recorded it.
    let added: BTreeMap<&RepoPath, &RepoPath> = differing
        .iter()
        .filter(|(_, (was, _))| was.is_none())
        .map(|(p, _)| (new.origin(p), *p))
        .collect();
    let mut out: BTreeMap<&RepoPath, &RepoPath> = differing
        .iter()
        .filter(|(_, (_, now))| now.is_none())
        .filter_map(|(p, _)| Some((*added.get(old.origin(p))?, *p)))
        .collect();

    // 2. The rest as a session's own renames are found (§5.3).
    let sources: BTreeSet<&RepoPath> = out.values().copied().collect();
    let mut gone = BaseManifest {
        tree: old_tree.clone(),
        entries: BTreeMap::new(),
    };
    let mut raw = BTreeMap::new();
    for (p, sides) in differing {
        match sides {
            (Some((blob, mode)), None) if !sources.contains(p) => {
                let e = ManifestEntry {
                    blob: blob.clone(),
                    mode: *mode,
                    size: 0,
                };
                gone.entries.insert((*p).clone(), e);
                raw.insert((*p).clone(), Raw::Absent);
            }
            (None, Some((blob, mode))) if !out.contains_key(p) => {
                let e = Raw::Present {
                    blob: blob.clone(),
                    mode: *mode,
                    staged: false,
                };
                raw.insert((*p).clone(), e);
            }
            _ => {}
        }
    }
    let folds = Folds {
        volume_case_sensitive: false,
        ignorecase: true,
    };
    let key = |p: &RepoPath| differing.get_key_value(p).map(|(k, _)| *k);
    let found = pair(&gone, &raw, folds);
    out.extend(found.iter().filter_map(|(n, v)| Some((key(n)?, key(v)?))));
    out
}

/// One side of a change: where to read it.
struct End<'r, 'v> {
    reader: &'r Reader<'v>,
    path: &'r RepoPath,
    blob: &'r BlobId,
    mode: u32,
    size: Kept<u64>,
}

impl<'r, 'v> End<'r, 'v> {
    fn of(reader: &'r Reader<'v>, path: &'r RepoPath, c: &'r Content) -> Result<Option<Self>> {
        let Some((blob, mode)) = c else {
            return Ok(None);
        };
        let size = reader.size(path, blob)?;
        Ok(Some(End {
            reader,
            path,
            blob,
            mode: *mode,
            size,
        }))
    }

    fn side(&self) -> FileSide {
        FileSide {
            blob: self.blob.clone(),
            mode: self.mode,
            size: self.size.ok(),
        }
    }

    fn is_link(&self) -> bool {
        self.mode == MODE_LINK
    }

    fn read(&self) -> Result<Kept<Vec<u8>>> {
        self.reader.read(self.path, self.blob, self.mode)
    }
}

fn describe(a: &Reader, b: &Reader, c: &Change, budget: &mut Budget) -> Result<FileChange> {
    let old = End::of(a, c.old_path, &c.old)?;
    let new = End::of(b, c.path, &c.new)?;
    let content = content_change(old.as_ref(), new.as_ref(), budget)?;
    Ok(FileChange {
        path: c.path.clone(),
        kind: c.kind(),
        old: old.map(|e| e.side()),
        new: new.map(|e| e.side()),
        content,
    })
}

fn content_change(
    old: Option<&End>,
    new: Option<&End>,
    budget: &mut Budget,
) -> Result<ContentChange> {
    let is_link = |e: Option<&End>| e.is_some_and(End::is_link);
    if let (Some(x), Some(y)) = (old, new)
        && x.blob == y.blob
        && x.is_link() == y.is_link()
    {
        return Ok(ContentChange::Same);
    }
    if is_link(old) || is_link(new) {
        return link_change(old, new, budget);
    }
    let gone = |e: Option<&End>| e.and_then(|e| e.size.err());
    if gone(old).is_some() || gone(new).is_some() {
        return Ok(ContentChange::Unavailable {
            old: gone(old),
            new: gone(new),
        });
    }
    let size = |e: Option<&End>| e.and_then(|e| e.size.ok()).unwrap_or(0);
    if let Some(reason) = budget.refuses(size(old), size(new)) {
        return Ok(ContentChange::Omitted { reason });
    }
    let read = |e: Option<&End>| e.map_or(Ok(Ok(Vec::new())), End::read);
    let (x, y) = match (read(old)?, read(new)?) {
        (Ok(x), Ok(y)) => (x, y),
        (x, y) => {
            return Ok(ContentChange::Unavailable {
                old: x.err(),
                new: y.err(),
            });
        }
    };
    if is_binary(&x) || is_binary(&y) {
        return Ok(ContentChange::Binary);
    }
    Ok(match budget.compare(&x, &y) {
        Some(d) => budget.show(d),
        None => ContentChange::Omitted {
            reason: CutReason::WorkLimit,
        },
    })
}

/// A change with a symlink on at least one side.
fn link_change(old: Option<&End>, new: Option<&End>, budget: &mut Budget) -> Result<ContentChange> {
    let target = |e: Option<&End>| match e.filter(|e| e.is_link()) {
        Some(e) => e.read().map(|kept| kept.map(Some)),
        None => Ok(Ok(None)),
    };
    let (x, y) = match (target(old)?, target(new)?) {
        (Ok(x), Ok(y)) => (x, y),
        (x, y) => {
            return Ok(ContentChange::Unavailable {
                old: x.err(),
                new: y.err(),
            });
        }
    };
    let bytes = [&x, &y]
        .iter()
        .map(|t| t.as_ref().map_or(0, Vec::len) as u64)
        .sum();
    if !budget.take_text(bytes) {
        return Ok(ContentChange::Omitted {
            reason: CutReason::TextLimit,
        });
    }
    let shown = |t: Option<Vec<u8>>| t.map(|t| String::from_utf8_lossy(&t).into_owned());
    Ok(ContentChange::Symlink {
        old: shown(x),
        new: shown(y),
    })
}

/// What is left of the limits, over all files.
struct Budget {
    file_bytes: u64,
    text: u64,
    work: u64,
}

impl Budget {
    /// Why files of these sizes are not even read; else their cost is taken.
    fn refuses(&mut self, old: u64, new: u64) -> Option<CutReason> {
        if old.max(new) > self.file_bytes {
            return Some(CutReason::FileTooLarge);
        }
        if self.text == 0 {
            return Some(CutReason::TextLimit);
        }
        let Some(left) = self.work.checked_sub(old + new) else {
            return Some(CutReason::WorkLimit);
        };
        self.work = left;
        None
    }

    fn take_text(&mut self, bytes: u64) -> bool {
        let left = self.text.checked_sub(bytes);
        self.text = left.unwrap_or(self.text);
        left.is_some()
    }

    fn compare(&mut self, old: &[u8], new: &[u8]) -> Option<LineDiff> {
        let granted = self.work.min(WORK_PER_FILE);
        let mut left = granted;
        let found = line_diff(old, new, &mut left);
        self.work -= granted - left;
        found
    }

    /// The hunks that fit, whole and in order.
    fn show(&mut self, d: LineDiff) -> ContentChange {
        let total = d.hunks.len();
        let mut lossy = false;
        let hunks: Vec<TextHunk> = d
            .hunks
            .into_iter()
            .take_while(|h| self.take_text(h.text.len() as u64))
            .map(|h| TextHunk {
                old_start: h.old_start,
                old_lines: h.old_lines,
                new_start: h.new_start,
                new_lines: h.new_lines,
                text: String::from_utf8(h.text).unwrap_or_else(|e| {
                    lossy = true;
                    String::from_utf8_lossy(e.as_bytes()).into_owned()
                }),
            })
            .collect();
        ContentChange::Text {
            omitted_hunks: total - hunks.len(),
            hunks,
            added: d.added,
            removed: d.removed,
            lossy,
        }
    }
}

fn totals(changes: &[Change]) -> DiffTotals {
    let mut t = DiffTotals {
        files: changes.len(),
        ..DiffTotals::default()
    };
    for c in changes {
        match c.kind() {
            ChangeKind::Added => t.added += 1,
            ChangeKind::Modified => t.modified += 1,
            ChangeKind::Deleted => t.deleted += 1,
            ChangeKind::Renamed { .. } => t.renamed += 1,
        }
    }
    t
}

/// What the limits kept out of `files`, and the `left` files after them.
fn cuts(files: &[FileChange], left: usize, limits: &DiffLimits) -> Vec<Cut> {
    let mut count: BTreeMap<CutReason, usize> = BTreeMap::new();
    if left > 0 {
        count.insert(CutReason::FileLimit, left);
    }
    for f in files {
        let reason = match f.content {
            ContentChange::Omitted { reason } => reason,
            ContentChange::Text {
                omitted_hunks: 1.., ..
            } => CutReason::TextLimit,
            _ => continue,
        };
        *count.entry(reason).or_default() += 1;
    }
    let limit = |reason: CutReason| match reason {
        CutReason::FileLimit => Some(limits.files as u64),
        CutReason::FileTooLarge => Some(limits.file_bytes),
        CutReason::TextLimit => Some(limits.text_bytes),
        CutReason::WorkLimit => None,
    };
    count
        .into_iter()
        .map(|(reason, count)| Cut {
            reason,
            count,
            limit: limit(reason),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The work of one diff is bounded over all its files, not for each.
    #[test]
    fn every_file_draws_on_the_same_work() {
        let mut budget = Budget {
            file_bytes: 100,
            text: 1000,
            work: 100,
        };
        assert_eq!(budget.refuses(30, 30), None);
        assert_eq!(budget.refuses(30, 30), Some(CutReason::WorkLimit));
        assert_eq!(budget.refuses(20, 20), None, "a smaller file still fits");
        assert_eq!(budget.work, 0);
        assert_eq!(budget.compare(b"a\n", b"b\n"), None);
    }

    #[test]
    fn comparing_costs_work_and_reading_alone_does_not_grant_it() {
        let (old, new) = (b"a\nb\nc\n", b"a\nx\nc\n");
        let mut budget = Budget {
            file_bytes: 100,
            text: 1000,
            work: 1000,
        };
        let found = budget.compare(old, new).expect("enough work");
        assert_eq!((found.added, found.removed), (1, 1));
        let spent = 1000 - budget.work;
        assert!(spent > 0);
        budget.work = spent - 1;
        assert_eq!(budget.compare(old, new), None);
    }
}
