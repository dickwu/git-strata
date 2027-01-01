//! §5.9 `build_manifest`: the identity of every file of an exported tree.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::time::SystemTime;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use strata_apfs::{Attrs, FileKind, WalkOptions, open_rooted_file, walk_with};
use strata_types::{
    BaseManifest, BlobId, Code, ManifestEntry, RepoConfig, RepoPath, StrataError, TreeOid,
};

use crate::Result;
use crate::context::{Excluded, Fold};
use crate::hash::{Got, blob_id, git_mode, hash_bytes, hash_file, is_special, read_path};

/// Fingerprint an isolated export before and after a command. Unlike a
/// workspace scan this has no exclusions or cache. The stamp includes change
/// metadata so writing a file and putting its old bytes back also invalidates
/// the result. It identifies this particular export, not another copy.
pub fn input_fingerprint(dir: &Path) -> Result<BlobId> {
    input_manifest(dir)?.fingerprint()
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    path: RepoPath,
    inode: u64,
    generation: u64,
    mode: u32,
    ctime: SystemTime,
    content: Option<(u32, BlobId)>,
}

#[derive(Serialize, Deserialize)]
pub struct InputManifest(Vec<Stamp>);

impl InputManifest {
    pub fn fingerprint(&self) -> Result<BlobId> {
        let mut digest = blake3::Hasher::new();
        for e in &self.0 {
            // Hash the original tuple, independent of the diagnostic index
            // format. Reviews made before per-path diagnostics stay valid.
            let entry = (
                e.path.as_str(),
                e.inode,
                e.generation,
                e.mode,
                e.ctime,
                &e.content,
            );
            serde_json::to_writer(&mut digest, &entry).map_err(|_| invalid_input(&e.path))?;
        }
        Ok(blob_id(digest.finalize()))
    }

    /// Count changed paths and return a bounded prefix in path order.
    /// A new file also changes its parent directories' timestamps. Report
    /// the file once, retaining directory-only changes such as an empty dir.
    pub fn changes(&self, before: &Self, limit: usize) -> (usize, Vec<RepoPath>) {
        let mut old: BTreeMap<_, _> = before.0.iter().map(|e| (&e.path, e)).collect();
        let mut changed = BTreeMap::new();
        for entry in &self.0 {
            let previous = old.remove(&entry.path);
            if previous != Some(entry) {
                // Only suppress a parent when it is a directory on both
                // sides (or new). A file replacing a directory matters too.
                let parent_only = entry.content.is_none()
                    && previous.is_none_or(|p| {
                        p.content.is_none() && p.inode == entry.inode && p.mode == entry.mode
                    });
                changed.insert(&entry.path, parent_only);
            }
        }
        changed.extend(old.into_iter().map(|(path, e)| (path, e.content.is_none())));
        let parents: BTreeSet<_> = changed
            .keys()
            .flat_map(|p| Path::new(p.as_str()).ancestors().skip(1))
            .collect();
        let mut paths = Vec::new();
        let mut count = 0;
        for (path, parent_only) in &changed {
            if !parent_only || !parents.contains(Path::new(path.as_str())) {
                count += 1;
                if paths.len() < limit {
                    paths.push((*path).clone());
                }
            }
        }
        (count, paths)
    }
}

fn invalid_input(path: &RepoPath) -> StrataError {
    StrataError::new(Code::Drift, "unsafe or changing candidate input")
        .with_detail(serde_json::json!({"reason":"candidate_changed", "path":path}))
}

/// Retain the individual stamps from the same rooted walk as the aggregate.
pub fn input_manifest(dir: &Path) -> Result<InputManifest> {
    let mut entries = Vec::new();
    // The rooted walk has a deterministic order and never follows links.
    for item in strata_apfs::walk(dir, &|_| true) {
        let (path, attrs) = item?;
        let content = match &attrs.kind {
            FileKind::Dir => None,
            kind => {
                if let FileKind::Symlink { target } = kind
                    && !internal_link(&path, target)
                {
                    return Err(invalid_input(&path));
                }
                match read_path(dir, &path, attrs.clone(), None, None)
                    .map_err(|_| invalid_input(&path))?
                {
                    Got::File(f) if !f.unstable && f.attrs == attrs => Some((f.mode, f.blob)),
                    _ => return Err(invalid_input(&path)),
                }
            }
        };
        entries.push(Stamp {
            path,
            inode: attrs.inode,
            generation: attrs.gen_count,
            mode: attrs.mode,
            ctime: attrs.ctime,
            content,
        });
    }
    Ok(InputManifest(entries))
}

// A leading .. may reach a sibling inside the export. A .. after a name
// could ascend from an intervening link's target; do not resolve it on disk.
fn internal_link(path: &RepoPath, target: &Path) -> bool {
    let mut depth = path.as_str().matches('/').count();
    let mut descending = false;
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => descending = true,
            Component::ParentDir if !descending && depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

/// Walks `dir` (an exported tree) and returns its manifest. Never writes the Store.
pub fn build_manifest(dir: &Path, tree: &TreeOid, config: &RepoConfig) -> Result<BaseManifest> {
    let x = Excluded::new(config, Fold::of(dir));
    let keep = move |p: &Path, _: &Attrs| !x.covers(p.to_str().unwrap_or_default());
    let mut found: Vec<(RepoPath, Attrs)> = Vec::new();
    for item in walk_with(dir, &WalkOptions::default(), &keep) {
        let (p, a) = item?;
        if is_special(&a.kind) {
            return Err(StrataError::new(
                Code::Unsupported,
                format!(
                    "{}: a FIFO, socket or device file in a base tree",
                    p.as_str()
                ),
            )
            .with_detail(serde_json::json!({ "path": p.as_str() })));
        }
        if !matches!(a.kind, FileKind::Dir) {
            found.push((p, a));
        }
    }
    let entries = found
        .into_par_iter()
        .map(|(p, a)| {
            let mode = git_mode(&a).expect("file or symlink");
            let (blob, size) = match &a.kind {
                FileKind::Symlink { target } => {
                    let b = target.as_os_str().as_bytes();
                    (hash_bytes(b), b.len() as u64)
                }
                _ => hash_file(&open_rooted_file(dir, &p)?, &dir.join(p.as_str()))?,
            };
            Ok((p, ManifestEntry { blob, mode, size }))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    Ok(BaseManifest {
        tree: tree.clone(),
        entries,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::{input_fingerprint, input_manifest};

    #[test]
    fn per_path_index_preserves_the_original_input_fingerprint_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/file"), "a").unwrap();
        symlink("dir/file", root.join("link")).unwrap();
        let mut digest = blake3::Hasher::new();
        for item in strata_apfs::walk(root, &|_| true) {
            let (path, attrs) = item.unwrap();
            let content = super::git_mode(&attrs).map(|mode| {
                let bytes: &[u8] = if path.as_str() == "link" {
                    b"dir/file"
                } else {
                    b"a"
                };
                (mode, super::hash_bytes(bytes))
            });
            let original = (
                path.as_str(),
                attrs.inode,
                attrs.gen_count,
                attrs.mode,
                attrs.ctime,
                content,
            );
            serde_json::to_writer(&mut digest, &original).unwrap();
        }
        assert_eq!(
            input_fingerprint(root).unwrap(),
            super::blob_id(digest.finalize())
        );
    }

    #[test]
    fn replacing_a_directory_with_a_file_reports_the_new_file_and_removed_child() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/file"), "a").unwrap();
        let before = input_manifest(root).unwrap();
        fs::remove_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir"), "b").unwrap();
        let (count, paths) = input_manifest(root).unwrap().changes(&before, 20);
        assert_eq!(count, 2);
        assert_eq!(
            serde_json::json!(paths),
            serde_json::json!(["dir", "dir/file"])
        );
    }

    #[test]
    fn input_changes_include_restores_deletions_and_nested_additions_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("old"), "old").unwrap();
        fs::write(root.join("restored"), "initial").unwrap();
        let before = input_manifest(root).unwrap();
        fs::remove_file(root.join("old")).unwrap();
        fs::write(root.join("restored"), "new").unwrap();
        fs::write(root.join("restored"), "initial").unwrap();
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("dir/sub/a"), "new").unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        let after = input_manifest(root).unwrap();
        let (count, paths) = after.changes(&before, 3);
        assert_eq!(count, 4);
        assert_eq!(
            serde_json::json!(paths),
            serde_json::json!(["dir/sub/a", "empty", "old"])
        );
        assert_eq!(after.changes(&after, 20), (0, vec![]));
        assert_eq!(after.changes(&before, 20).1[3].as_str(), "restored");
    }

    #[test]
    fn the_whole_export_is_controlled_even_when_bytes_are_restored() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("source");
        let stamp = || input_fingerprint(root).unwrap();
        fs::write(&file, "one").unwrap();
        let initial = stamp();
        assert_eq!(stamp(), initial);
        fs::write(&file, "two").unwrap();
        fs::write(&file, "one").unwrap();
        let restored = stamp();
        assert_ne!(initial, restored);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let executable = stamp();
        assert_ne!(restored, executable);
        fs::create_dir(root.join(".git")).unwrap();
        let added = stamp();
        assert_ne!(executable, added);
        fs::write(root.join(".git/extra"), "not ignored").unwrap();
        assert_ne!(added, stamp());
        let link = root.join(".git/link");
        symlink("../source", &link).unwrap();
        let linked = stamp();
        fs::remove_file(&link).unwrap();
        symlink("extra", &link).unwrap();
        assert_ne!(linked, stamp());
        fs::remove_file(&link).unwrap();
        symlink("../../outside", &link).unwrap();
        assert!(input_fingerprint(root).is_err());
    }
}
