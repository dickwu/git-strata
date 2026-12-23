//! §4.1 `Tracker`: the in-process state between scans (attribute cache, raw
//! difference, last overlay, index, X, warnings). Never persisted.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use strata_types::{BaseGen, BlobId, RepoPath};

use strata_apfs::{WatchOptions, Watcher, watch_with};

use crate::classify::Raw;
use crate::context::Fold;
use crate::hash::Cached;
use crate::inbox::Inbox;
use crate::overlay::Overlay;
use crate::scan::{Keys, XSet};
use crate::{OverlayWarning, Result};

/// Everything a scan replaces at once (compute works on a copy and commits
/// it only on success, §5.5 step 7).
#[derive(Clone, Debug, Default)]
pub(crate) struct State {
    pub cache: BTreeMap<RepoPath, Cached>,
    pub raw: BTreeMap<RepoPath, Raw>,
    pub last: Option<Overlay>,
    pub base: Option<BaseGen>,
    pub tracked: Option<BTreeSet<RepoPath>>,
    pub ignorecase: Option<bool>,
    /// The volume's case sensitivity, read on the first scan.
    pub volume_cs: Option<bool>,
    pub keys: Option<Keys>,
    pub x: Option<XSet>,
    pub unstable: BTreeSet<RepoPath>,
    /// What this pass stored as it read it (a checkpoint's scan, §5.6).
    pub stored: BTreeMap<RepoPath, BlobId>,
    /// Warnings by the path they are about.
    pub warn: BTreeMap<RepoPath, Vec<OverlayWarning>>,
    pub warnings: Vec<OverlayWarning>,
    /// A scan has succeeded since `new` or `reset`.
    pub scanned: bool,
}

impl State {
    pub fn flatten_warnings(&mut self) {
        self.warnings = self.warn.values().flatten().cloned().collect();
    }
}

/// The daemon's per-workspace scan state (held under its own mutex).
pub struct Tracker {
    pub(crate) root: PathBuf,
    pub(crate) st: State,
    pub(crate) inbox: Inbox,
    watcher: Option<Watcher>,
    #[cfg(feature = "test-seams")]
    flush_event: std::sync::Mutex<Option<strata_apfs::WatchEvent>>,
}

impl Tracker {
    /// Empty cache, `needs_full()` true: the first scan is cold.
    pub fn new(root: &Path, capacity: usize) -> Tracker {
        Tracker {
            root: root.to_path_buf(),
            st: State::default(),
            inbox: Inbox::new(root, capacity, Fold::of(root)),
            watcher: None,
            #[cfg(feature = "test-seams")]
            flush_event: std::sync::Mutex::new(None),
        }
    }

    /// The dirty set the watcher callback (or the daemon) feeds.
    pub fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    /// Start (or restart) watching the root; events go to `inbox()`.
    /// `.git` is always excluded at the source; pass `deps_dirs` and
    /// `seed_caches` through [`watch_exclude_paths`] so those trees are
    /// not watched (config.md). X still filters in `Inbox::note`.
    pub fn watch(&mut self) -> Result<()> {
        self.watch_excluding(&watch_exclude_paths(&[], &[]))
    }

    /// [`watch`] with an explicit exclude list (already including `.git`
    /// when built by [`watch_exclude_paths`]).
    pub fn watch_excluding(&mut self, exclude: &[RepoPath]) -> Result<()> {
        self.watcher = None;
        self.st.scanned = false;
        self.inbox.require_full();
        let inbox = self.inbox.clone();
        let opts = WatchOptions {
            exclude: exclude.to_vec(),
        };
        self.watcher = Some(watch_with(&self.root, &opts, move |ev| inbox.note(&ev))?);
        Ok(())
    }

    /// `Watcher::flush()` when watching (best effort, not a barrier; never
    /// from the watcher callback). Without a watcher it does nothing.
    pub fn flush(&self) {
        if let Some(w) = &self.watcher {
            w.flush();
        }
        #[cfg(feature = "test-seams")]
        if let Some(event) = self
            .flush_event
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            self.inbox.note(&event);
        }
    }

    /// Simulate a watcher callback queued until the next flush. Test only;
    /// permits proving the hook ordering without an OS event service.
    #[cfg(feature = "test-seams")]
    pub fn event_on_flush(&self, event: strata_apfs::WatchEvent) {
        *self.flush_event.lock().unwrap_or_else(|p| p.into_inner()) = Some(event);
    }

    /// The base of the latest scan; `None` before the first one.
    pub fn base(&self) -> Option<&BaseGen> {
        self.st.base.as_ref()
    }

    /// The overlay of the latest scan.
    pub fn last(&self) -> Option<&Overlay> {
        self.st.last.as_ref()
    }

    /// The current warnings (status reads them).
    pub fn warnings(&self) -> &[OverlayWarning] {
        &self.st.warnings
    }

    /// The next scan must walk the whole tree.
    pub fn needs_full(&self) -> bool {
        !self.st.scanned || self.inbox.needs_full()
    }

    /// After the workspace became a new tree: drop cache, raw difference and
    /// the watcher; the next scan is cold.
    pub fn reset(&mut self) {
        self.watcher = None;
        self.st = State::default();
        self.inbox.clear_full();
    }
}

/// Directories the watcher should exclude at the source: `.git`, then the
/// repo's `deps_dirs` and `seed_caches` (deduplicated). Nested paths are
/// kept here so the callback can still filter them if the 8-path
/// `FSEventStreamSetExclusionPaths` cap drops a child; the stream helper
/// collapses them.
pub fn watch_exclude_paths(deps_dirs: &[RepoPath], seed_caches: &[RepoPath]) -> Vec<RepoPath> {
    let git = RepoPath::try_from(".git".to_owned()).expect("valid path");
    let mut out = vec![git];
    for p in deps_dirs.iter().chain(seed_caches) {
        if out.iter().any(|q| q.as_str() == p.as_str()) {
            continue;
        }
        out.push(p.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rp(s: &str) -> RepoPath {
        RepoPath::try_from(s.to_owned()).unwrap()
    }

    #[test]
    fn watch_exclude_paths_starts_with_git_then_deps_and_caches() {
        let deps = [rp("node_modules"), rp("vendor"), rp("public/pdfium")];
        let caches = [
            rp("src-tauri/target"),
            rp(".next/cache"),
            rp("node_modules/.cache"),
        ];
        let got: Vec<_> = watch_exclude_paths(&deps, &caches)
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        assert_eq!(
            got,
            [
                ".git",
                "node_modules",
                "vendor",
                "public/pdfium",
                "src-tauri/target",
                ".next/cache",
                "node_modules/.cache",
            ]
        );
    }

    #[test]
    fn watch_exclude_paths_dedups_git_and_overlaps() {
        let deps = [rp(".git"), rp("node_modules")];
        let caches = [rp("node_modules")];
        let got: Vec<_> = watch_exclude_paths(&deps, &caches)
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        assert_eq!(got, [".git", "node_modules"]);
        assert_eq!(
            watch_exclude_paths(&[], &[])
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect::<Vec<_>>(),
            [".git"]
        );
    }
}
