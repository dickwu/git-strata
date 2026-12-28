//! §5.9 `build_manifest`: the identity of every file of an exported tree.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rayon::prelude::*;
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
    let mut digest = blake3::Hasher::new();
    // The rooted walk has a deterministic order and never follows links.
    for item in strata_apfs::walk(dir, &|_| true) {
        let (path, attrs) = item?;
        let invalid = || {
            StrataError::new(Code::Drift, "unsafe or changing candidate input")
                .with_detail(serde_json::json!({"reason":"candidate_changed", "path":path}))
        };
        let content = match &attrs.kind {
            FileKind::Dir => None,
            kind => {
                if let FileKind::Symlink { target } = kind
                    && !internal_link(&path, target)
                {
                    return Err(invalid());
                }
                match read_path(dir, &path, attrs.clone(), None, None)? {
                    Got::File(f) if !f.unstable && f.attrs == attrs => Some((f.mode, f.blob)),
                    _ => return Err(invalid()),
                }
            }
        };
        let entry = (
            path.as_str(),
            attrs.inode,
            attrs.gen_count,
            attrs.mode,
            attrs.ctime,
            content,
        );
        serde_json::to_writer(&mut digest, &entry).map_err(|_| invalid())?;
    }
    Ok(blob_id(digest.finalize()))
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

    use super::input_fingerprint;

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
