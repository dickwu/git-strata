//! Choose at most 8 absolute directories for `FSEventStreamSetExclusionPaths`.
//! Nested excludes collapse to the parent; the callback filter in
//! `translate` still applies to the full `WatchOptions.exclude` list.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use crate::casefold::case_fold_eq;
use strata_types::RepoPath;

/// Apple's `FSEvents.h`: "A maximum of 8 directories maybe specified."
pub(crate) const STREAM_EXCLUSION_PATH_LIMIT: usize = 8;

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

fn is_under(parent: &str, child: &str, case_sensitive: bool) -> bool {
    if parent.is_empty() {
        return true;
    }
    let p: Vec<String> = parent.split('/').map(nfc).collect();
    let c: Vec<String> = child.split('/').map(nfc).collect();
    if p.len() > c.len() {
        return false;
    }
    p.iter().zip(&c).all(|(a, b)| {
        if case_sensitive {
            a == b
        } else {
            case_fold_eq(a, b)
        }
    })
}

/// Absolute directories to pass to `FSEventStreamSetExclusionPaths`.
/// Shallower paths win; a child of an already selected path is dropped;
/// at most [`STREAM_EXCLUSION_PATH_LIMIT`] entries remain. The input order
/// is otherwise preserved among paths of equal depth.
pub(crate) fn stream_exclusion_paths(
    canonical_root: &Path,
    exclude: &[RepoPath],
    case_sensitive: bool,
) -> Vec<PathBuf> {
    let mut items: Vec<(usize, usize, String)> = exclude
        .iter()
        .map(|p| nfc(p.as_str()))
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, s)| (s.split('/').count(), i, s))
        .collect();
    items.sort_by_key(|(depth, orig, _)| (*depth, *orig));

    let mut selected: Vec<String> = Vec::new();
    for (_, _, s) in items {
        if selected.iter().any(|p| is_under(p, &s, case_sensitive)) {
            continue;
        }
        selected.push(s);
        if selected.len() == STREAM_EXCLUSION_PATH_LIMIT {
            break;
        }
    }

    let root = {
        let mut b = canonical_root.as_os_str().as_bytes();
        while b.len() > 1 && b.ends_with(b"/") {
            b = &b[..b.len() - 1];
        }
        PathBuf::from(OsStr::from_bytes(b))
    };
    selected.into_iter().map(|rel| root.join(rel)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn rp(s: &str) -> RepoPath {
        RepoPath::try_from(s.to_owned()).unwrap()
    }

    fn paths(excl: &[&str], cs: bool) -> Vec<PathBuf> {
        let v: Vec<RepoPath> = excl.iter().copied().map(rp).collect();
        stream_exclusion_paths(Path::new("/tmp/x"), &v, cs)
    }

    fn names(excl: &[&str], cs: bool) -> Vec<String> {
        paths(excl, cs)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn stream_exclusion_paths_collapses_nested_and_caps_at_eight() {
        assert_eq!(
            names(&["node_modules", "node_modules/.cache"], true),
            vec!["/tmp/x/node_modules"]
        );
        assert_eq!(
            names(&["node_modules/.cache", "node_modules"], true),
            vec!["/tmp/x/node_modules"],
            "shallower wins even when listed second"
        );

        let many: &[&str] = &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
        let got = names(many, true);
        assert_eq!(got.len(), STREAM_EXCLUSION_PATH_LIMIT);
        assert_eq!(
            got,
            [
                "/tmp/x/a", "/tmp/x/b", "/tmp/x/c", "/tmp/x/d", "/tmp/x/e", "/tmp/x/f", "/tmp/x/g",
                "/tmp/x/h"
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );

        // A typical tool list: .git + 4 deps + 3 caches → 8 raw, 7 after collapse.
        let tool = names(
            &[
                ".git",
                "node_modules",
                "public/mediapipe/wasm",
                "public/pdfium",
                "public/file-viewer",
                "src-tauri/target",
                ".next/cache",
                "node_modules/.cache",
            ],
            true,
        );
        // Shallower first (so a 8-cap keeps parents); equal depth keeps input order.
        // public/mediapipe/wasm is depth 3, so it comes after the depth-2 caches.
        assert_eq!(
            tool,
            vec![
                "/tmp/x/.git",
                "/tmp/x/node_modules",
                "/tmp/x/public/pdfium",
                "/tmp/x/public/file-viewer",
                "/tmp/x/src-tauri/target",
                "/tmp/x/.next/cache",
                "/tmp/x/public/mediapipe/wasm",
            ]
        );
        assert!(tool.len() <= STREAM_EXCLUSION_PATH_LIMIT);
    }

    #[test]
    fn stream_exclusion_paths_folds_case_on_insensitive_volumes() {
        assert_eq!(
            names(&["Node_Modules", "node_modules/.cache"], false),
            vec!["/tmp/x/Node_Modules"]
        );
        assert_eq!(
            names(&["Node_Modules", "node_modules/.cache"], true),
            vec!["/tmp/x/Node_Modules", "/tmp/x/node_modules/.cache"]
        );
    }

    #[test]
    fn stream_exclusion_paths_joins_the_canonical_root() {
        let v = [rp("node_modules")];
        assert_eq!(
            stream_exclusion_paths(Path::new("/Volumes/GWD/ws"), &v, true),
            vec![PathBuf::from("/Volumes/GWD/ws/node_modules")]
        );
        assert!(stream_exclusion_paths(Path::new("/tmp/x"), &[], true).is_empty());
    }
}
