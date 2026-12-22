//! Copy files of a recorded version out of the store (overlay.md "Recorded
//! versions").
//!
//! The copy is built in a private directory beside the target, then renamed
//! into place in one step that refuses a taken name. The target appears
//! complete or not at all, and nothing that exists is ever written to.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::json;
use strata_apfs::{
    IoSide, RenameMode, case_fold_eq, classify_io_error, create_file_rooted, mkdir_rooted,
    open_rooted, remove_tree_rooted, rename_rooted, symlink_rooted,
};
use strata_store::Store;
use strata_types::{BlobId, Checkpoint, Code, RepoPath, StrataError};

use crate::checkpoint::invalid;
use crate::hash::{blob_id, hash_bytes};
use crate::overlay::{MODE_EXEC, rp};
use crate::version::{Gone, Reader, Source, Version, at_or_under, no_such_path};
use crate::{EXPORT_TEMP_PREFIX, Result};

/// Missing files an error names; it counts the rest.
const MISSING_SHOWN: usize = 20;

pub struct ExportRequest<'a> {
    /// Files of the version, or directories with everything under them.
    pub paths: &'a [RepoPath],
    /// Absolute. The export creates it, in a directory that exists.
    pub target: &'a Path,
    /// Directories to create nothing in, besides the store's own root.
    pub protected: &'a [&'a Path],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Exported {
    pub target: PathBuf,
    pub files: u64,
    pub symlinks: u64,
    /// In the files.
    pub bytes: u64,
}

/// Copy `req.paths` as checkpoint `cp` has them to the new directory
/// `req.target`. Every file is verified against its recorded id while it is
/// copied.
pub fn export_checkpoint(store: &Store, cp: &Checkpoint, req: &ExportRequest) -> Result<Exported> {
    let version = version_for(store, cp, req.paths)?;
    let reader = version.reader(store);
    let items = select(&reader, req.paths)?;
    refuse_missing(&reader, &items)?;
    let place = Place::new(store, req)?;
    let staged = place.stage()?;
    copy_all(&reader, &items, &staged)
        .and_then(|done| staged.land().map(|()| done))
        .map_err(|e| staged.discard(e))
}

/// As much of `cp`'s version as `paths` need. A file the checkpoint has its
/// own copy of does not need the base, and can outlive it.
fn version_for(store: &Store, cp: &Checkpoint, paths: &[RepoPath]) -> Result<Version> {
    let copies = Version::copies_of(store, cp)?;
    let reader = copies.reader(store);
    match paths.iter().find(|p| reader.content(p).is_none()) {
        None => Ok(copies),
        Some(p) => Version::of_checkpoint(store, cp).map_err(|e| base_needed(e, p)),
    }
}

/// `e`, with the path that needs the base if the base is what is missing.
fn base_needed(mut e: StrataError, p: &RepoPath) -> StrataError {
    if e.code == Code::NoSuchPath {
        e.message = format!(
            "{}; without it only files the checkpoint recorded can be exported, by their exact paths, and {p} is not one",
            e.message
        );
        e.detail.get_or_insert_with(|| json!({}))["path"] = json!(p);
    }
    e
}

struct Item {
    path: RepoPath,
    blob: BlobId,
    mode: u32,
}

fn select(reader: &Reader, paths: &[RepoPath]) -> Result<Vec<Item>> {
    if paths.is_empty() {
        return Err(invalid("paths", "name at least one path to export".into()));
    }
    let names = reader.names();
    let mut picked: BTreeSet<&str> = BTreeSet::new();
    for p in paths {
        let mut found = at_or_under(&names, p.as_str()).peekable();
        if found.peek().is_none() {
            return Err(no_such_path(p, "the checkpoint's version"));
        }
        picked.extend(found);
    }
    let item = |p: &str| {
        let path = rp(p);
        let (blob, mode) = reader.content(&path)?;
        Some(Item { path, blob, mode })
    };
    Ok(picked.into_iter().filter_map(item).collect())
}

/// Say everything that is missing before anything is created.
fn refuse_missing(reader: &Reader, items: &[Item]) -> Result<()> {
    let mut missing = Vec::new();
    for i in items {
        if let Err(why) = reader.size(&i.path, &i.blob)? {
            missing.push((&i.path, why));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(content_missing(&missing))
}

fn content_missing(missing: &[(&RepoPath, Gone)]) -> StrataError {
    let shown: Vec<_> = missing
        .iter()
        .take(MISSING_SHOWN)
        .map(|(path, why)| json!({ "path": path, "why": why }))
        .collect();
    StrataError::new(
        Code::NoSuchPath,
        format!(
            "the store no longer has the content of {} selected file(s), {} first; nothing was exported",
            missing.len(),
            missing[0].0
        ),
    )
    .with_detail(json!({
        "reason": "content_missing",
        "missing": shown,
        "missing_total": missing.len(),
    }))
}

/// Where the export goes: a free name in an existing directory.
struct Place {
    /// Canonical.
    parent: PathBuf,
    parent_id: Identity,
    name: RepoPath,
    staging: RepoPath,
}

impl Place {
    fn new(store: &Store, req: &ExportRequest) -> Result<Place> {
        let (parent, name) = split(req.target)?;
        let found = fs::metadata(&parent);
        let found = found.map_err(|e| classify_io_error(&e, IoSide::Read, &parent))?;
        let suffix = unsafe { libc::arc4random() };
        let place = Place {
            parent,
            parent_id: identity(&found),
            name,
            staging: rp(&format!("{EXPORT_TEMP_PREFIX}{suffix:08x}")),
        };
        let mut protected = std::iter::once(store.root()).chain(req.protected.iter().copied());
        let target = place.target();
        if let Some(dir) = protected.find(|d| holds(d, &target) || place.belongs_to(d)) {
            return Err(place.protected(dir));
        }
        match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(place),
            Err(e) => Err(classify_io_error(&e, IoSide::Read, &target)),
            Ok(_) => Err(place.taken()),
        }
    }

    /// Whether `dir`, which is not there now, has this place. Its parent and
    /// its name are all there is to know it by.
    fn belongs_to(&self, dir: &Path) -> bool {
        let name = dir.file_name().and_then(OsStr::to_str);
        id_at(dir).is_none()
            && dir.parent().and_then(id_at) == Some(self.parent_id)
            && name.is_some_and(|n| case_fold_eq(n, self.name.as_str()))
    }

    fn target(&self) -> PathBuf {
        self.parent.join(self.name.as_str())
    }

    /// The name of the private directory until it gets `staging`.
    fn unnamed(&self) -> RepoPath {
        rp(&format!("{}.new", self.staging.as_str()))
    }

    fn taken(&self) -> StrataError {
        let target = self.target();
        StrataError::new(
            Code::Exists,
            format!(
                "{} exists; an export only creates a new directory",
                target.display()
            ),
        )
        .with_detail(json!({ "reason": "target_exists", "path": target }))
    }

    fn protected(&self, dir: &Path) -> StrataError {
        let target = self.target();
        StrataError::new(
            Code::InvalidInput,
            format!(
                "{} is at or inside {}, which git-strata manages or only reads; export somewhere else",
                target.display(),
                dir.display()
            ),
        )
        .with_detail(json!({ "reason": "target_protected", "path": target, "inside": dir }))
    }

    /// Create the private directory. It gets its name by the kind of rename
    /// that finishes the export, so that a volume without one is found out
    /// before anything is copied.
    fn stage(&self) -> Result<Staged<'_>> {
        let unnamed = self.unnamed();
        mkdir_rooted(&self.parent, &unnamed, 0o777, false)?;
        let staged = self.hold(&unnamed).map_err(|e| {
            let dir = self.parent.join(unnamed.as_str());
            // It goes only if it is empty, as the export's is.
            match fs::remove_dir(&dir) {
                Err(why) if !absent(&why) => left_at(e, "may be", &dir),
                _ => e,
            }
        })?;
        rename_rooted(&self.parent, &unnamed, &self.staging, RenameMode::Excl)
            .map_err(|e| staged.discard(self.no_rename(e)))?;
        Ok(staged)
    }

    fn hold(&self, dir: &RepoPath) -> Result<Staged<'_>> {
        let handle = open_rooted(&self.parent, dir)?;
        let meta = handle
            .metadata()
            .map_err(|e| classify_io_error(&e, IoSide::Read, &self.parent))?;
        Ok(Staged {
            place: self,
            handle,
            id: identity(&meta),
        })
    }

    /// `e`, in terms of the target if its volume is the reason.
    fn no_rename(&self, e: StrataError) -> StrataError {
        if e.code != Code::Unsupported {
            return e;
        }
        let fs_type = e.detail.map(|mut d| d["fs_type"].take());
        StrataError::new(
            Code::Unsupported,
            format!(
                "the volume of {} cannot rename a directory only if the new name is free, which keeps \
                 an export from replacing anything; export to an APFS volume and copy it from there",
                self.target().display()
            ),
        )
        .with_detail(json!({
            "reason": "target_volume",
            "path": self.target(),
            "fs_type": fs_type,
        }))
    }
}

/// The private directory the copy is built in. It is in a directory of the
/// user's, where others can move, replace or delete it. The open handle stays
/// on the one that was created.
struct Staged<'a> {
    place: &'a Place,
    handle: File,
    id: Identity,
}

impl Staged<'_> {
    /// Where it has to be until it lands.
    fn path(&self) -> PathBuf {
        self.place.parent.join(self.place.staging.as_str())
    }

    fn is_at(&self, path: &Path) -> io::Result<bool> {
        fs::symlink_metadata(path).map(|found| identity(&found) == self.id)
    }

    /// Fail if it is not there any more: what has its name now is not the
    /// export's to write to.
    fn check(&self) -> Result<()> {
        let path = self.path();
        match self.is_at(&path) {
            Ok(true) => Ok(()),
            Err(e) if !absent(&e) => Err(classify_io_error(&e, IoSide::Read, &path)),
            _ => Err(self.moved()),
        }
    }

    fn moved(&self) -> StrataError {
        let path = self.path();
        StrataError::new(
            Code::NoSuchPath,
            format!(
                "the unfinished copy {} is not there any more (moved, replaced, deleted, or its volume is gone); nothing was exported",
                path.display()
            ),
        )
        .with_detail(json!({ "reason": "export_moved", "path": path }))
    }

    /// Give the finished copy its name.
    fn land(&self) -> Result<()> {
        self.check()?;
        let to = self.place;
        rename_rooted(&to.parent, &to.staging, &to.name, RenameMode::Excl).map_err(
            |e| match e.code {
                Code::Exists => to.taken(),
                _ => e,
            },
        )?;
        match self.is_at(&to.target()) {
            // Replaced between the check and the rename.
            Ok(false) => Err(self.moved()),
            _ => Ok(()),
        }
    }

    /// Remove the unfinished copy, unless somebody took it. `e` names what is
    /// left of it.
    fn discard(&self, e: StrataError) -> StrataError {
        let at = self.last_path();
        if let (Ok(true), Ok((dir, name))) = (self.is_at(&at), split(&at))
            // Whoever moved it out of its directory, wherever that is by now,
            // or gave it another name means to keep it.
            && id_at(&dir) == Some(self.place.parent_id)
            && (name == self.place.staging || name == self.place.unnamed())
        {
            // What this does not remove is still found below.
            let _ = remove_tree_rooted(&dir, &name);
        }
        self.name_left(e)
    }

    /// `e`, with where the copy is, unless it is known to be deleted.
    fn name_left(&self, e: StrataError) -> StrataError {
        let at = self.last_path();
        let elsewhere = match self.is_at(&at) {
            Ok(true) => return left_at(e, "is", &at),
            Ok(false) => true,
            Err(why) => absent(&why),
        };
        // The handle outlives a deletion, but not the loss of the volume.
        if elsewhere && self.handle.metadata().is_ok() {
            return e;
        }
        left_at(e, "may be", &at)
    }

    /// The path the kernel has for it. Of a deleted directory it is the last
    /// one, where something else may be.
    fn last_path(&self) -> PathBuf {
        path_of(&self.handle).unwrap_or_else(|_| self.path())
    }
}

/// Device and inode.
type Identity = (u64, u64);

fn identity(m: &Metadata) -> Identity {
    (m.dev(), m.ino())
}

fn id_at(path: &Path) -> Option<Identity> {
    fs::metadata(path).ok().map(|m| identity(&m))
}

/// Whether `e` says that nothing is at a path.
fn absent(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn path_of(dir: &File) -> io::Result<PathBuf> {
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes into buf.
    if unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let path = buf.split(|&b| b == 0).next().unwrap_or_default();
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

/// `e`, with where the unfinished copy `is` ("is", "may be") left.
fn left_at(mut e: StrataError, is: &str, left: &Path) -> StrataError {
    e.message = format!(
        "{}; its unfinished copy {is} left at {}",
        e.message,
        left.display()
    );
    e.detail.get_or_insert_with(|| json!({}))["leftover"] = json!(left);
    e
}

/// The canonical parent of `target`, and the name it is to get in there.
fn split(target: &Path) -> Result<(PathBuf, RepoPath)> {
    let name = target.file_name().and_then(OsStr::to_str);
    let name = name.and_then(|n| RepoPath::try_from(n.to_owned()).ok());
    let (true, Some(parent), Some(name)) = (target.is_absolute(), target.parent(), name) else {
        let shown = target.display();
        return Err(invalid(
            "target",
            format!("{shown} is not an absolute path to a new directory"),
        ));
    };
    match fs::canonicalize(parent) {
        Ok(parent) => Ok((parent, name)),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(StrataError::new(
            Code::NoSuchPath,
            format!(
                "{} does not exist; an export creates only the last directory of its target",
                parent.display()
            ),
        )
        .with_detail(json!({ "reason": "target_parent_missing", "path": parent }))),
        Err(e) => Err(classify_io_error(&e, IoSide::Read, parent)),
    }
}

/// Whether `dir` is `place` or above it, by identity: another spelling, case
/// or link to a directory is still that directory.
fn holds(dir: &Path, place: &Path) -> bool {
    id_at(dir).is_some_and(|d| place.ancestors().any(|a| id_at(a) == Some(d)))
}

fn copy_all(reader: &Reader, items: &[Item], to: &Staged) -> Result<Exported> {
    let dir = to.path();
    let mut done = Exported {
        target: to.place.target(),
        files: 0,
        symlinks: 0,
        bytes: 0,
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut made = "";
    for i in items {
        // A gc may have taken it since the look before.
        let from = reader.open(&i.path, &i.blob, i.mode)?;
        let from = from.map_err(|why| content_missing(&[(&i.path, why)]))?;
        to.check()?;
        if let Some((parent, _)) = i.path.as_str().rsplit_once('/')
            && parent != made
        {
            mkdir_rooted(&dir, &rp(parent), 0o777, true).map_err(|e| clash(e, &i.path))?;
            made = parent;
        }
        match from {
            Source::Link(target) => {
                reader.verify(&i.path, &i.blob, &hash_bytes(&target))?;
                symlink_rooted(&dir, &i.path, OsStr::from_bytes(&target))
                    .map_err(|e| clash(e, &i.path))?;
                done.symlinks += 1;
            }
            Source::File(from) => {
                done.bytes += copy(reader, i, from, &dir, &mut buf)?;
                done.files += 1;
            }
        }
    }
    Ok(done)
}

fn copy(reader: &Reader, i: &Item, mut from: File, dir: &Path, buf: &mut [u8]) -> Result<u64> {
    let perm = if i.mode == MODE_EXEC { 0o777 } else { 0o666 };
    let mut to = create_file_rooted(dir, &i.path, perm).map_err(|e| clash(e, &i.path))?;
    let mut hash = blake3::Hasher::new();
    let mut bytes = 0;
    loop {
        let n = match from.read(buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(classify_io_error(&e, IoSide::Read, &reader.shown(&i.path))),
        };
        hash.update(&buf[..n]);
        to.write_all(&buf[..n])
            .map_err(|e| classify_io_error(&e, IoSide::Write, &dir.join(i.path.as_str())))?;
        bytes += n as u64;
    }
    reader.verify(&i.path, &i.blob, &blob_id(hash.finalize()))?;
    Ok(bytes)
}

/// The staging directory was empty, so a name taken in it is another file of
/// this export: the target's volume does not tell the two names apart.
fn clash(e: StrataError, p: &RepoPath) -> StrataError {
    if !matches!(e.code, Code::Exists | Code::NotDirectory) {
        return e;
    }
    StrataError::new(
        Code::Exists,
        format!("{p} and another exported file have the same name on the target's volume; export them separately"),
    )
    .with_detail(json!({ "reason": "name_clash", "path": p }))
}
