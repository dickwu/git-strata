//! Seed files that `git status` shows and no overlay does.

use strata_apfs::attrs_of;
use strata_types::RepoPath;

use crate::Result;
use crate::compute::frame;
use crate::context::{Base, WorkspaceRef};
use crate::hash::is_shape_error;
use crate::tracker::State;

/// What stands at a path of `seed_files` although git neither tracks nor
/// ignores it. X3 (§5.1) keeps every untracked seed file out of the overlay,
/// because the ones strata copied are ignored; content that something else put
/// there is passed over without a warning.
pub fn unignored_seeds(ws: &WorkspaceRef<'_>, base: &Base) -> Result<Vec<RepoPath>> {
    let (seeds, _) = ws.config.seed_files();
    let mut found = Vec::new();
    for p in seeds {
        if base.manifest.entries.contains_key(&p) {
            continue;
        }
        match attrs_of(ws.root, &p) {
            Ok(_) => {}
            Err(e) if is_shape_error(&e) => continue,
            Err(e) => return Err(e),
        }
        if !ws.git.is_ignored(ws.root, &p)? {
            found.push(p);
        }
    }
    if !found.is_empty() {
        // Tracked under this or another spelling: the overlay lists it.
        let keys = frame(ws, base, &State::default())?.keys;
        found.retain(|p| !keys.has(p.as_str()));
    }
    Ok(found)
}
