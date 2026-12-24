//! Seed caches change trees by rename (§5.7.1). A build cache can hold most
//! of a workspace's entries (a Rust `target` has hundreds of thousands), and
//! a clone of it reads them all, as does every walk that looks for late
//! writes in it. So a move leaves the cache where it is until the swap, and
//! then renames it from the old tree into the new one. The files stay the
//! same files: whoever still writes to one writes to the new tree, and the
//! old tree has nothing of it to look through.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use strata_apfs::RenameMode;
use strata_types::{RepoConfig, RepoPath};

use crate::activity::{ctime_ns, under};
use crate::sys::{lstat, rp};

/// The configured seed caches that a move may rename. The carry clones the
/// others: one inside a dependency directory (`deps::nested_seed_caches`), and
/// one with files of the workspace's commit in it, whose paths are `tracked`.
pub(crate) fn candidates(cfg: &RepoConfig, tracked: &[RepoPath], fold: bool) -> Vec<RepoPath> {
    let nested = strata_deps::nested_seed_caches(cfg);
    let has_tracked = |c: &RepoPath| tracked.iter().any(|p| under(p.as_str(), c.as_str(), fold));
    cfg.seed_caches
        .iter()
        .filter(|c| !nested.contains(c) && !has_tracked(c))
        .cloned()
        .collect()
}

/// What a move did with the seed caches in its old tree. It is kept with the
/// carry record, for everyone who later asks what changed in that tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Grafted {
    /// The caches that are in the new tree now.
    pub caches: BTreeSet<String>,
    /// The directories they were in, each with the ctime the rename left.
    pub parents: BTreeMap<String, i128>,
    /// The caches that are in the old tree, as all of them are until the swap.
    /// Any build makes them again, so nothing in them counts as a change.
    pub left: Vec<RepoPath>,
}

/// Right after the swap: renames each of `caches` from the tree `old` into
/// the tree `new`, both in `root`. A cache stays in the old tree where a build
/// has already started a new one, and where the rename is refused. `m0_ns` is
/// the newest ctime the old tree may show.
pub(crate) fn graft(
    root: &Path,
    old: &str,
    new: &str,
    caches: &[RepoPath],
    m0_ns: i128,
) -> Grafted {
    let mut done = Grafted::default();
    for cache in caches {
        let name = cache.as_str();
        let from = rp(format!("{old}/{name}"));
        let to = rp(format!("{new}/{name}"));
        let parent = name.rsplit_once('/').map_or("", |(parent, _)| parent);
        let stat = || lstat(&root.join(old).join(parent)).ok().flatten();
        let before = stat();
        match strata_apfs::rename_rooted(root, &from, &to, RenameMode::Excl) {
            Ok(()) => {
                done.caches.insert(name.to_owned());
                done.note(parent, before, stat(), m0_ns);
            }
            // Removed since the carry saw it: there is nothing to take over.
            Err(_) if matches!(lstat(&root.join(from.as_str())), Ok(None)) => {}
            Err(_) => done.left.push(cache.clone()),
        }
    }
    done
}

impl Grafted {
    /// Records `parent`, which a cache was just renamed out of, unless someone
    /// else changed it too: its ctime had to be a known one, and the link
    /// count, which counts every entry of a directory, one less since.
    fn note(
        &mut self,
        parent: &str,
        before: Option<Metadata>,
        after: Option<Metadata>,
        m0_ns: i128,
    ) {
        let known = self.parents.remove(parent);
        let (Some(before), Some(after)) = (before, after) else {
            return;
        };
        let at = ctime_ns(&before);
        if (at <= m0_ns || known == Some(at)) && after.nlink() + 1 == before.nlink() {
            self.parents.insert(parent.to_owned(), ctime_ns(&after));
        }
    }

    /// The paths of `changed` (`activity::changed_since` of the old tree at
    /// `tree`) that something other than the graft changed.
    pub(crate) fn others(&self, tree: &Path, mut changed: Vec<String>) -> Vec<String> {
        changed.retain(|path| !self.left.iter().any(|c| under(path, c.as_str(), false)));
        changed.retain(|path| match lstat(&tree.join(path)) {
            Ok(None) => !self.caches.contains(path),
            Ok(Some(md)) => self.parents.get(path) != Some(&ctime_ns(&md)),
            Err(_) => true,
        });
        changed
    }
}
