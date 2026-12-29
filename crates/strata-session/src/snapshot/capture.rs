//! Reading the workspaces of a session twice (session.md, "Snapshots").
//!
//! All repos are read, then all are read again with the same trackers. A
//! tracker re-reads a file only when its attributes or generation count say
//! it was written since, so a second pass that read no file and found the
//! same entries proves that every captured file held its captured content at
//! the moment between the two passes, in every repo at once. That is as far
//! as it goes: the volume offers no atomic read of several trees, and one
//! `write()` that runs while its file is read may show in neither pass.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};
use strata_gitio::Git;
use strata_overlay::{
    Base, DEFAULT_DIRTY_CAPACITY, OverlayWarning, RESTORE_TEMP_PREFIX, Tracker, WorkspaceRef,
};
use strata_store::{MoveState, SessionRecord, snapshot_ref};
use strata_types::{
    CheckpointId, CheckpointReason, Code, DepsFacts, EntryKind, OverlayEntry, RepoConfig, RepoName,
    RepoPath, SnapshotDeps, SnapshotId, SnapshotRepo, StrataError, Uncaptured, UncapturedKind,
    WorkspaceState,
};

use super::SnapshotTrackers;
use crate::dispatch::each_repo;
use crate::status::non_empty_dir;
use crate::{Result, Sessions};

/// How many changed paths a refusal lists per repo.
const CHANGED_PATHS_MAX: usize = 20;

/// Paths a manifest cannot name, by kind.
type LeftOut = BTreeMap<UncapturedKind, BTreeSet<RepoPath>>;

/// The tracker of one workspace: the caller's, or a cold one of our own.
enum Scan<'t> {
    Lent(&'t mut Tracker),
    Own(Box<Tracker>),
}

impl Scan<'_> {
    fn get(&mut self) -> &mut Tracker {
        match self {
            Scan::Lent(t) => t,
            Scan::Own(t) => t,
        }
    }
}

/// One workspace, checked and ready to be read.
struct Source<'a, 't> {
    ws: &'a WorkspaceState,
    generation: u64,
    cfg: &'a RepoConfig,
    git: &'a Git,
    base: Base,
    sealed: DepsFacts,
    scan: Mutex<Scan<'t>>,
}

/// What one read of a workspace saw.
pub(crate) struct Read {
    /// Against the base, by path.
    pub(crate) entries: Vec<OverlayEntry>,
    pub(super) left_out: LeftOut,
    /// Files that were written while they were read, or that a process has
    /// mapped writable: no content is proven for them.
    unstable: BTreeSet<RepoPath>,
    /// Files whose content this read had to read.
    files_read: u64,
    deps: DepsFacts,
    checkpoint: Option<CheckpointId>,
}

impl Read {
    pub(crate) fn uncaptured(&self) -> Vec<Uncaptured> {
        self.left_out
            .iter()
            .filter_map(|(kind, paths)| Uncaptured::of(*kind, paths.iter().cloned()))
            .collect()
    }

    fn left_out_paths(&self) -> BTreeSet<(UncapturedKind, &RepoPath)> {
        let kinds = self.left_out.iter();
        kinds
            .flat_map(|(kind, paths)| paths.iter().map(|p| (*kind, p)))
            .collect()
    }

    /// What `later`, a second read with the same tracker, says against this
    /// one. `None`: no write to anything captured began in between.
    fn differs(&self, later: &Read) -> Option<Value> {
        let mut paths: BTreeSet<&RepoPath> = self.unstable.union(&later.unstable).collect();
        let (before, after) = (by_path(&self.entries), by_path(&later.entries));
        paths.extend(
            before
                .keys()
                .chain(after.keys())
                .filter(|p| before.get(*p) != after.get(*p)),
        );
        let (was, is) = (self.left_out_paths(), later.left_out_paths());
        paths.extend(was.symmetric_difference(&is).map(|(_, p)| *p));
        let deps = self.deps != later.deps;
        if paths.is_empty() && later.files_read == 0 && !deps {
            return None;
        }
        Some(changed_json(paths, later.files_read, deps))
    }
}

fn by_path(entries: &[OverlayEntry]) -> BTreeMap<&RepoPath, &OverlayEntry> {
    entries.iter().map(|e| (&e.path, e)).collect()
}

fn changed_json<'p>(
    paths: impl IntoIterator<Item = &'p RepoPath>,
    rewritten: u64,
    deps: bool,
) -> Value {
    let paths: Vec<&RepoPath> = paths.into_iter().collect();
    json!({
        "count": paths.len(),
        "paths": &paths[..paths.len().min(CHANGED_PATHS_MAX)],
        "files_rewritten": rewritten,
        "deps_changed": deps,
    })
}

/// A checkpoint that gave up because files kept changing under it.
fn still_changing(e: &StrataError) -> bool {
    e.code == Code::Busy
        && e.detail.as_ref().and_then(|d| d.get("reason")) == Some(&json!("workspace_changing"))
}

/// Every workspace of one session.
pub(crate) struct Capture<'a, 't> {
    sessions: &'a Sessions<'a>,
    seen: &'a SessionRecord,
    repos: Vec<RepoName>,
    sources: BTreeMap<RepoName, Source<'a, 't>>,
}

impl<'a, 't> Capture<'a, 't> {
    /// Check that every workspace is one strata can answer for. Writes
    /// nothing.
    pub(crate) fn prepare(
        sessions: &'a Sessions<'a>,
        seen: &'a SessionRecord,
        mut trackers: SnapshotTrackers<'t>,
    ) -> Result<Self> {
        let id = &seen.manifest.id;
        let intents = sessions.store.move_intents(id)?;
        if let Some(i) = intents.iter().find(|i| i.state == MoveState::Swapping) {
            let message = format!(
                "move {} of {id}/{} stopped in its swap; it waits for recover",
                i.n, i.repo
            );
            return Err(
                StrataError::new(Code::InvalidInput, message).with_detail(json!({
                    "reason": "move_awaiting_recover",
                    "session": id,
                    "repo": i.repo,
                    "n": i.n,
                })),
            );
        }
        let mut sources = BTreeMap::new();
        for (repo, ws) in &seen.manifest.repos {
            let scan = match trackers.remove(repo) {
                Some(t) => Scan::Lent(t),
                None => Scan::Own(Box::new(Tracker::new(&ws.path, DEFAULT_DIRTY_CAPACITY))),
            };
            sources.insert(repo.clone(), source(sessions, seen, repo, ws, scan)?);
        }
        Ok(Self {
            sessions,
            seen,
            repos: seen.manifest.repos.keys().cloned().collect(),
            sources,
        })
    }

    fn each<T: Send>(
        &self,
        phase: &str,
        f: impl Fn(&RepoName, &Source<'a, 't>) -> Result<T> + Sync,
    ) -> Result<BTreeMap<RepoName, T>> {
        let seam = |r: &RepoName| self.sessions.seams.hit(phase, Some(r));
        let done = each_repo(&self.repos, &seam, &|r| {
            self.sessions.refuse_if_shut_down()?;
            f(r, &self.sources[r])
        })?;
        Ok(done.into_iter().collect())
    }

    /// Read every repo without writing anything anywhere.
    pub(crate) fn survey(&self) -> Result<BTreeMap<RepoName, Read>> {
        self.each("snapshot.survey", |repo, src| self.read(repo, src))
    }

    /// `refs/strata/snapshots/<id>` at each head, create-only.
    pub(super) fn create_refs(&self, id: &SnapshotId) -> Result<()> {
        let name = snapshot_ref(id);
        self.each("snapshot.ref", |_, src| {
            src.git.update_ref(&name, &src.ws.head, None)
        })?;
        Ok(())
    }

    /// The first read: a checkpoint of each tracked repo and a scan of each
    /// sibling. `Err` inside: these repos never held still.
    pub(super) fn checkpoint(
        &self,
        id: &SnapshotId,
    ) -> Result<std::result::Result<BTreeMap<RepoName, Read>, BTreeMap<RepoName, Value>>> {
        let reads = self.each("snapshot.capture", |repo, src| {
            if !src.ws.tracked {
                return self.read(repo, src).map(Some);
            }
            match self.record(id, repo, src) {
                Err(e) if still_changing(&e) => Ok(None),
                r => r.map(Some),
            }
        })?;
        let moving: BTreeMap<RepoName, Value> = reads
            .iter()
            .filter(|(_, r)| r.is_none())
            .map(|(repo, _)| (repo.clone(), changed_json([], 0, false)))
            .collect();
        if !moving.is_empty() {
            return Ok(Err(moving));
        }
        let reads = reads.into_iter().filter_map(|(k, v)| Some((k, v?)));
        Ok(Ok(reads.collect()))
    }

    /// The second read of every repo, and its ref. Empty: `first` holds.
    pub(super) fn verify(
        &self,
        id: &SnapshotId,
        first: &BTreeMap<RepoName, Read>,
    ) -> Result<BTreeMap<RepoName, Value>> {
        let name = snapshot_ref(id);
        let found = self.each("snapshot.reread", |repo, src| {
            let at = src.git.read_ref(&name)?;
            if at.as_ref() != Some(&src.ws.head) {
                let message = format!("{name} of {repo} is not where the snapshot put it");
                return Err(
                    StrataError::new(Code::HeadMoved, message).with_detail(json!({
                        "reason": "snapshot_ref_moved",
                        "repo": repo,
                        "ref": name,
                        "expected": src.ws.head,
                        "actual": at,
                    })),
                );
            }
            Ok(first[repo].differs(&self.read(repo, src)?))
        })?;
        let changed = found.into_iter().filter_map(|(k, v)| Some((k, v?)));
        Ok(changed.collect())
    }

    /// The manifest rows of a verified first read.
    pub(super) fn manifest(
        &self,
        reads: BTreeMap<RepoName, Read>,
    ) -> BTreeMap<RepoName, SnapshotRepo> {
        reads
            .into_iter()
            .map(|(repo, read)| {
                let src = &self.sources[&repo];
                let row = SnapshotRepo {
                    tracked: src.ws.tracked,
                    generation: src.generation,
                    head: src.ws.head.clone(),
                    base: src.ws.base.clone(),
                    checkpoint: read.checkpoint,
                    uncaptured: read.uncaptured(),
                    deps: SnapshotDeps {
                        sealed: src.sealed.clone(),
                        found: read.deps,
                    },
                };
                (repo, row)
            })
            .collect()
    }

    fn workspace<'s>(&'s self, repo: &'s RepoName, src: &'s Source<'a, 't>) -> WorkspaceRef<'s> {
        WorkspaceRef {
            session: &self.seen.manifest.id,
            repo,
            root: &src.ws.path,
            config: src.cfg,
            git: src.git,
            store: self.sessions.store,
        }
    }

    fn read(&self, repo: &RepoName, src: &Source<'a, 't>) -> Result<Read> {
        let mut scan = lock(&src.scan);
        let ws = self.workspace(repo, src);
        let seen = strata_overlay::compute(&ws, &src.base, scan.get(), None)?;
        let files_read = seen.stats.files_hashed;
        self.judge(repo, src, seen.overlay.entries, &seen.warnings, files_read)
    }

    fn record(&self, id: &SnapshotId, repo: &RepoName, src: &Source<'a, 't>) -> Result<Read> {
        let mut scan = lock(&src.scan);
        let ws = self.workspace(repo, src);
        let reason = CheckpointReason::snapshot(id);
        let cp = strata_overlay::checkpoint(&ws, &src.base, Some(scan.get()), reason)?;
        let files_read = cp.stats.files_hashed;
        let read = self.judge(repo, src, cp.checkpoint.entries, &cp.warnings, files_read)?;
        Ok(Read {
            checkpoint: Some(cp.checkpoint.id),
            ..read
        })
    }

    fn judge(
        &self,
        repo: &RepoName,
        src: &Source<'a, 't>,
        entries: Vec<OverlayEntry>,
        warnings: &[OverlayWarning],
        files_read: u64,
    ) -> Result<Read> {
        let mut left_out = LeftOut::new();
        let mut unstable = BTreeSet::new();
        for w in warnings {
            let (kind, path) = match w {
                OverlayWarning::Unstable { path } => {
                    unstable.insert(path.clone());
                    continue;
                }
                OverlayWarning::SpecialModeBits { path, .. } => (UncapturedKind::ModeBits, path),
                OverlayWarning::SpecialFile { path } => (UncapturedKind::SpecialFiles, path),
                OverlayWarning::EmbeddedRepo { path } => (UncapturedKind::EmbeddedRepos, path),
            };
            // The scan names these also where git ignores them, and what is
            // ignored is no content of the repo.
            if kind == UncapturedKind::ModeBits || !src.git.is_ignored(&src.ws.path, path)? {
                left_out.entry(kind).or_default().insert(path.clone());
            }
        }
        let seeds = strata_overlay::unignored_seeds(&self.workspace(repo, src), &src.base)?;
        if !seeds.is_empty() {
            left_out.insert(UncapturedKind::SeedFiles, seeds.into_iter().collect());
        }
        if !src.ws.tracked && !entries.is_empty() {
            let from = entries.iter().filter_map(|e| match &e.kind {
                EntryKind::Renamed { from, .. } => Some(from.clone()),
                _ => None,
            });
            let paths = entries.iter().map(|e| e.path.clone()).chain(from).collect();
            left_out.insert(UncapturedKind::UntrackedChanges, paths);
        }
        let ctx = self.sessions.deps_ctx(repo)?;
        Ok(Read {
            entries,
            left_out,
            unstable,
            files_read,
            deps: strata_deps::facts_of(&ctx, &src.ws.path)?,
            checkpoint: None,
        })
    }
}

fn lock<'m, 't>(scan: &'m Mutex<Scan<'t>>) -> MutexGuard<'m, Scan<'t>> {
    scan.lock().unwrap_or_else(|p| p.into_inner())
}

/// One workspace's row, configuration and base, refused when strata cannot
/// say what its directory holds.
fn source<'a, 't>(
    sessions: &'a Sessions<'a>,
    seen: &'a SessionRecord,
    repo: &RepoName,
    ws: &'a WorkspaceState,
    scan: Scan<'t>,
) -> Result<Source<'a, 't>> {
    let id = &seen.manifest.id;
    let row = seen.workspaces.get(repo);
    match sessions.unhealthy(seen, repo, ws)? {
        None => {}
        Some("unknown") => {
            let message = format!("workspace {id}/{repo} is Unknown; see git-strata status --session {id}");
            return Err(StrataError::new(Code::Unknown, message).with_detail(json!({
                "reason": "workspace_unknown",
                "session": id,
                "repo": repo,
                "scene": row.and_then(|r| r.scene.clone()),
            })));
        }
        Some(_) => {
            let message = format!("workspace {id}/{repo} or its shadow repository is missing");
            return Err(
                StrataError::new(Code::NoSuchPath, message).with_detail(json!({
                    "reason": "workspace_missing",
                    "session": id,
                    "repo": repo,
                    "path": ws.path,
                })),
            );
        }
    }
    let restore: PathBuf = seen
        .manifest
        .root
        .join(format!("{RESTORE_TEMP_PREFIX}{repo}"));
    if non_empty_dir(&restore)? {
        let message = format!(
            "an interrupted restore left {}; see git-strata status --session {id}",
            restore.display()
        );
        return Err(StrataError::new(Code::Unknown, message)
            .with_detail(json!({ "reason": "restore_scene", "repo": repo, "path": restore })));
    }
    let git = sessions.git(repo)?;
    let tree = git.tree_of(&ws.head)?;
    if tree != ws.base.tree {
        let message = format!(
            "{} of {id}/{repo} has tree {tree}, not its base's {}",
            ws.head, ws.base.tree
        );
        return Err(StrataError::new(Code::Corrupt, message).with_detail(json!({
            "reason": "head_tree",
            "repo": repo,
            "head": ws.head,
            "tree": tree,
            "base_tree": ws.base.tree,
        })));
    }
    let sealed = strata_deps::find_set(sessions.store, repo, &ws.base.deps)?.ok_or_else(|| {
        StrataError::new(
            Code::Corrupt,
            format!("dependency set {} of {repo} is missing", ws.base.deps),
        )
        .with_detail(json!({ "reason": "deps_set_missing", "deps": ws.base.deps }))
    })?;
    Ok(Source {
        ws,
        generation: row.map_or(0, |r| r.generation),
        cfg: sessions.repo_cfg(repo)?,
        git,
        base: sessions.base_of(&ws.base)?,
        sealed: DepsFacts::from(&sealed),
        scan: Mutex::new(scan),
    })
}
