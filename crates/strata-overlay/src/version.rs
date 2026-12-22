//! One recorded version of a repo: a checkpoint's overlay over the base it
//! was taken on (overlay.md "Recorded versions"). It is read back from the
//! store and the base directory alone; no workspace is involved and nothing
//! is written.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::ops::Bound;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::{FileKind, IoSide, attrs_of, classify_io_error, open_rooted_file};
use strata_store::Store;
use strata_types::{BaseGen, BaseManifest, BlobId, Checkpoint, Code, RepoPath, StrataError};

use crate::Result;
use crate::context::Base;
use crate::hash::hash_bytes;
use crate::overlay::{MODE_LINK, Overlay, entry_from};
use crate::restore::{Content, View};

/// A checkpoint's version of its repo, or a base as it is.
#[derive(Clone, Debug)]
pub struct Version {
    pub(crate) base: Base,
    pub(crate) overlay: Overlay,
}

impl Version {
    /// Base `g` with nothing changed on it. `NoSuchPath` (`base_missing`)
    /// when the store no longer has its manifest.
    pub fn of_base(store: &Store, g: &BaseGen) -> Result<Version> {
        let manifest = store.manifest(&g.repo, &g.tree)?.ok_or_else(|| {
            StrataError::new(
                Code::NoSuchPath,
                format!("base {} of {} is no longer in the store", g.tree, g.repo),
            )
            .with_detail(json!({ "reason": "base_missing", "repo": g.repo, "tree": g.tree }))
        })?;
        Ok(Version::on(store, g, manifest))
    }

    fn on(store: &Store, g: &BaseGen, manifest: BaseManifest) -> Version {
        Version {
            base: Base {
                r#gen: g.clone(),
                manifest: Arc::new(manifest),
                dir: store.base_dir(g),
            },
            overlay: Overlay::empty(g.clone()),
        }
    }

    /// What checkpoint `cp` recorded, over its own base.
    pub fn of_checkpoint(store: &Store, cp: &Checkpoint) -> Result<Version> {
        Version::of_base(store, &cp.base)?.with_checkpoint(cp)
    }

    /// The files checkpoint `cp` has its own copies of. They are all of its
    /// version that can be told without the base: a path missing here may
    /// still be in the version.
    pub(crate) fn copies_of(store: &Store, cp: &Checkpoint) -> Result<Version> {
        let unknown = BaseManifest {
            tree: cp.base.tree.clone(),
            entries: BTreeMap::new(),
        };
        Version::on(store, &cp.base, unknown).with_checkpoint(cp)
    }

    /// Checkpoint `cp` of this version's base, sharing the loaded manifest.
    pub fn with_checkpoint(&self, cp: &Checkpoint) -> Result<Version> {
        debug_assert_eq!(cp.base, self.base.r#gen);
        let overlay = Overlay::from_checkpoint(cp);
        overlay.validate()?;
        Ok(Version {
            base: self.base.clone(),
            overlay,
        })
    }

    /// This version's base with nothing changed on it.
    pub fn without_changes(&self) -> Version {
        Version {
            base: self.base.clone(),
            overlay: Overlay::empty(self.base.r#gen.clone()),
        }
    }

    pub(crate) fn reader<'v>(&'v self, store: &'v Store) -> Reader<'v> {
        Reader {
            store,
            base: &self.base,
            view: View::new(&self.overlay, &self.base.manifest),
            base_dir: self.base.dir.is_dir(),
        }
    }
}

/// Content that is recorded but no longer kept. Open and closed sessions pin
/// what their checkpoints need; an archived session pins nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gone {
    /// The checkpoint's own copy of the file is not in the blob store.
    BlobMissing,
    /// The file is unchanged from the base, and the base's files are not there.
    BaseMissing,
}

/// `T`, unless what it is made from is no longer kept.
pub(crate) type Kept<T> = std::result::Result<T, Gone>;

/// Where the bytes at a path come from.
pub(crate) enum Source {
    File(File),
    /// A symlink's target.
    Link(Vec<u8>),
}

/// A version's content, path by path.
pub(crate) struct Reader<'v> {
    store: &'v Store,
    base: &'v Base,
    view: View<'v>,
    base_dir: bool,
}

impl<'v> Reader<'v> {
    pub(crate) fn content(&self, p: &RepoPath) -> Content {
        self.view.content(p)
    }

    /// The path the overlay says `p` was renamed from; else `p`.
    pub(crate) fn origin(&self, p: &'v RepoPath) -> &'v RepoPath {
        self.view.entry(p).and_then(entry_from).unwrap_or(p)
    }

    /// Every path the version has.
    pub(crate) fn names(&self) -> BTreeSet<&'v str> {
        self.view.live().into_iter().map(RepoPath::as_str).collect()
    }

    /// The size at `p`, or why its bytes are not kept.
    pub(crate) fn size(&self, p: &RepoPath, blob: &BlobId) -> Result<Kept<u64>> {
        if !self.view.is_base(p) {
            return Ok(self.store.blob_size(blob)?.ok_or(Gone::BlobMissing));
        }
        let size = self.base.manifest.entries.get(p).map(|e| e.size);
        Ok(size.filter(|_| self.base_dir).ok_or(Gone::BaseMissing))
    }

    /// The bytes at `p`, not verified.
    pub(crate) fn open(&self, p: &RepoPath, blob: &BlobId, mode: u32) -> Result<Kept<Source>> {
        if self.view.is_base(p) {
            return self.open_base(p, mode);
        }
        let Some(f) = self.store.open_blob(blob)? else {
            return Ok(Err(Gone::BlobMissing));
        };
        Ok(Ok(match mode {
            MODE_LINK => Source::Link(self.read_all(p, f)?),
            _ => Source::File(f),
        }))
    }

    fn open_base(&self, p: &RepoPath, mode: u32) -> Result<Kept<Source>> {
        let found = match mode {
            MODE_LINK => attrs_of(&self.base.dir, p).map(|a| match a.kind {
                FileKind::Symlink { target } => {
                    Some(Source::Link(target.as_os_str().as_bytes().to_vec()))
                }
                _ => None,
            }),
            _ => open_rooted_file(&self.base.dir, p).map(|f| Some(Source::File(f))),
        };
        match found {
            Ok(Some(source)) => Ok(Ok(source)),
            Err(e) if matches!(e.code, Code::NoSuchPath | Code::NotDirectory) => {
                Ok(Err(Gone::BaseMissing))
            }
            Err(e) if !matches!(e.code, Code::NotFile | Code::IsDirectory) => Err(e),
            _ => Err(self.damaged(p, "is not the kind of file the manifest records", None)),
        }
    }

    /// The bytes at `p`, verified against the recorded id.
    pub(crate) fn read(&self, p: &RepoPath, blob: &BlobId, mode: u32) -> Result<Kept<Vec<u8>>> {
        let bytes = match self.open(p, blob, mode)? {
            Err(gone) => return Ok(Err(gone)),
            Ok(Source::Link(target)) => target,
            Ok(Source::File(f)) => self.read_all(p, f)?,
        };
        self.verify(p, blob, &hash_bytes(&bytes))?;
        Ok(Ok(bytes))
    }

    /// `Corrupt` unless the bytes found at `p` are the recorded ones.
    pub(crate) fn verify(&self, p: &RepoPath, recorded: &BlobId, found: &BlobId) -> Result<()> {
        if recorded == found {
            return Ok(());
        }
        Err(self.damaged(
            p,
            "does not have the recorded content",
            Some((recorded, found)),
        ))
    }

    fn read_all(&self, p: &RepoPath, mut f: File) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        f.read_to_end(&mut out)
            .map_err(|e| classify_io_error(&e, IoSide::Read, &self.shown(p)))?;
        Ok(out)
    }

    /// The file the bytes at `p` come from, for messages.
    pub(crate) fn shown(&self, p: &RepoPath) -> PathBuf {
        if self.view.is_base(p) {
            self.base.dir.join(p.as_str())
        } else {
            PathBuf::from(p.as_str())
        }
    }

    fn damaged(&self, p: &RepoPath, why: &str, ids: Option<(&BlobId, &BlobId)>) -> StrataError {
        StrataError::new(
            Code::Corrupt,
            format!("the stored copy of {} {why}", self.shown(p).display()),
        )
        .with_detail(json!({
            "reason": "content_mismatch",
            "path": p,
            "expected": ids.map(|i| i.0),
            "actual": ids.map(|i| i.1),
        }))
    }
}

/// `p` itself and everything under it, of the sorted `names`.
pub(crate) fn at_or_under<'n, 's>(
    names: &'s BTreeSet<&'n str>,
    p: &str,
) -> impl Iterator<Item = &'n str> + use<'n, 's> {
    let dir = format!("{p}/");
    let from = (Bound::Included(dir.as_str()), Bound::Unbounded);
    let under = names.range::<str, _>(from).copied();
    names
        .get(p)
        .copied()
        .into_iter()
        .chain(under.take_while(move |q| q.starts_with(&dir)))
}

/// `NoSuchPath`: `p` names nothing in any version looked at.
pub(crate) fn no_such_path(p: &RepoPath, where_: &str) -> StrataError {
    StrataError::new(Code::NoSuchPath, format!("{p} is not in {where_}"))
        .with_detail(json!({ "reason": "not_in_version", "path": p }))
}
