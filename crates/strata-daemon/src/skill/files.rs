//! All mutations go through the APFS rooted operations. The trusted root is
//! HOME (or / for an absolute external XDG path). Parents are opened one
//! component at a time with O_NOFOLLOW, including for cleanup.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use strata_apfs::{
    Attrs, FileKind, IoSide, RenameMode, WalkOptions, attrs_of, classify_io_error,
    clone_sibling_rooted, create_file_rooted, list_dir, mkdir_rooted, open_rooted_file,
    remove_rooted_checked, rename_rooted_guarded, retry_eintr, walk_with,
};
use strata_session::catalog::content_hash;
use strata_types::{Code, RepoPath};

use super::{Changes, FILES, Hashes, Result, error};

pub(super) fn path(name: impl Into<String>) -> RepoPath {
    RepoPath::try_from(name.into()).expect("fixed relative skill path")
}

pub(super) fn attrs(root: &Path, name: &RepoPath) -> Result<Option<Attrs>> {
    match attrs_of(root, name) {
        Ok(a) => Ok(Some(a)),
        Err(e) if e.code == Code::NoSuchPath => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn read(root: &Path, name: &RepoPath, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_rooted_file(root, name)?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| classify_io_error(&e, IoSide::Read, &root.join(name.as_str())))?;
    if bytes.len() as u64 > limit {
        return Err(error(
            Code::TooLarge,
            "skill_file_too_large",
            "Skill file exceeds its size limit.",
        ));
    }
    Ok(bytes)
}

pub(super) const WRITER: &str = ".agents/.git-strata-skill.lock";

/// Probe the parent required for atomic state writes without taking the lock,
/// opening a writer or following a link. First use may need to create .agents.
pub(super) fn can_write_state(home: &Path) -> bool {
    let dir = match strata_apfs::open_rooted(home, &path(".agents")) {
        Err(e) if e.code == Code::NoSuchPath => strata_apfs::open_root(home),
        result => result,
    };
    dir.is_ok_and(|dir| {
        // SAFETY: the live descriptor pins the directory and "." is terminated.
        unsafe {
            libc::faccessat(
                dir.as_raw_fd(),
                c".".as_ptr(),
                libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            ) == 0
        }
    })
}

/// No fallback to a path-based open when the lock or a parent is a link.
/// An automatic attempt never waits behind another writer.
pub(super) fn writer(home: &Path) -> Result<File> {
    mkdir_rooted(home, &path(".agents"), 0o700, true)?;
    let name = path(WRITER);
    let file = match create_file_rooted(home, &name, 0o600) {
        Ok(f) => f,
        Err(e) if e.code == Code::Exists => open_rooted_file(home, &name)?,
        Err(e) => return Err(e),
    };
    retry_eintr(|| {
        // SAFETY: this descriptor stays open until the entire operation ends.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    })
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            error(
                Code::Busy,
                "skill_busy",
                "Another git-strata skill writer is active. Retry shortly.",
            )
        } else {
            classify_io_error(&e, IoSide::Write, &home.join(name.as_str()))
        }
    })?;
    confirm_file(home, &name, &file)?;
    Ok(file)
}

/// Bind the path to the descriptor returned by open/create, even if another
/// writer replaces it before the first attributes lookup.
pub(super) fn confirm_file(root: &Path, name: &RepoPath, file: &File) -> Result<Attrs> {
    let id = file
        .metadata()
        .map_err(|e| classify_io_error(&e, IoSide::Read, &root.join(name.as_str())))?;
    let current = attrs_of(root, name)?;
    if current.kind != FileKind::File || current.inode != id.ino() {
        return Err(changed());
    }
    Ok(current)
}

/// Unexpected entries, including links and subdirectories, are local data.
/// Never open their contents or allocate without a bound for a local file.
pub(super) fn hashes(home: &Path, dir: &RepoPath, previous: &Hashes) -> Result<Option<Hashes>> {
    let mut hashes = Hashes::new();
    for item in list_dir(home, Some(dir)) {
        let (file, a) = item?;
        let name = file.as_str().rsplit('/').next().unwrap();
        if a.kind != FileKind::File
            || a.size > 1024 * 1024
            || !(FILES.iter().any(|&(n, _)| n == name) || previous.contains_key(name))
        {
            return Ok(None);
        }
        hashes.insert(
            name.to_owned(),
            content_hash(&read(home, &file, 1024 * 1024)?),
        );
    }
    Ok(Some(hashes))
}

pub(super) fn sibling(name: &RepoPath, suffix: &str) -> RepoPath {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let offset = name.as_str().rfind('/').map_or(0, |i| i + 1);
    let (prefix, leaf) = name.as_str().split_at(offset);
    path(format!(
        "{prefix}.{}.{suffix}-{}-{stamp}",
        leaf.trim_start_matches('.'),
        std::process::id()
    ))
}

/// Exclusive creation also prevents a stale temporary or backup from ever
/// becoming an overwrite target.
pub(super) fn write_new(root: &Path, name: &RepoPath, bytes: &[u8], mode: u32) -> Result<Attrs> {
    let mut file = create_file_rooted(root, name, mode)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        if let Ok(owned) = confirm_file(root, name, &file) {
            let _ = remove_rooted_checked(root, name, &owned);
        }
        return Err(classify_io_error(
            &e,
            IoSide::AfterWrite,
            &root.join(name.as_str()),
        ));
    }
    confirm_file(root, name, &file)
}

fn changed() -> strata_types::StrataError {
    error(
        Code::Busy,
        "skill_changed",
        "Skill data changed while staging. Retry the update.",
    )
}

fn same_entry(root: &Path, name: &RepoPath, expected: &Attrs) -> Result<bool> {
    Ok(attrs(root, name)?.is_some_and(|a| a.inode == expected.inode && a.kind == expected.kind))
}

/// Keep an ambiguous exchange result under a recovery name. Never move a
/// stranger's entry just because it occupies a temporary path.
fn retain(root: &Path, temp: &RepoPath, expected: &Attrs, name: &RepoPath) -> Result<String> {
    let backup = sibling(name, "backup");
    rename_rooted_guarded(root, temp, &backup, RenameMode::Excl, || {
        if !same_entry(root, temp, expected)? {
            return Err(changed());
        }
        Ok(())
    })?;
    Ok(root.join(backup.as_str()).display().to_string())
}

/// Only exchange the two entries that were inspected. A writer can replace
/// either name before or after the syscall. In particular, a different live
/// inode after a swap belongs to that writer and must never be swapped back.
struct Replacement<'a> {
    root: &'a Path,
    temp: &'a RepoPath,
    staged: &'a Attrs,
    name: &'a RepoPath,
    before: Option<&'a Attrs>,
}

impl Replacement<'_> {
    fn mode(&self) -> RenameMode {
        if self.before.is_some() {
            RenameMode::Swap
        } else {
            RenameMode::Excl
        }
    }

    fn apply(
        &self,
        guard: &dyn Fn() -> Result<()>,
        incoming: impl Fn(&RepoPath) -> Result<bool>,
        displaced: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        let Self {
            root,
            temp,
            staged,
            name,
            before,
        } = *self;
        rename_rooted_guarded(root, temp, name, self.mode(), || {
            // The guard may read the entire backup. Verify the staged
            // payload after that work, including edits through an open fd.
            guard()?;
            if !incoming(temp)? {
                return Err(changed());
            }
            let owned = if staged.kind == FileKind::Dir {
                same_entry(root, temp, staged)?
            } else {
                attrs(root, temp)?.as_ref() == Some(staged)
            };
            if !owned || attrs(root, name)?.as_ref() != before {
                return Err(changed());
            }
            Ok(())
        })?;
        self.finish(guard, incoming, displaced)
    }

    fn finish(
        &self,
        guard: &dyn Fn() -> Result<()>,
        incoming: impl Fn(&RepoPath) -> Result<bool>,
        displaced: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        let Self {
            root,
            temp,
            staged,
            name,
            before,
        } = *self;
        // A symlink, a directory or an editor's atomic save can arrive in
        // the last syscall interval. Pin what was actually displaced. Never
        // roll it back over a subsequent edit to either side.
        let actual = before.map(|_| attrs_of(root, temp)).transpose()?;
        let check_live = || {
            if !same_entry(root, name, staged)? || !incoming(name)? {
                return Err(changed());
            }
            if let Some(old) = &actual
                && !same_entry(root, temp, old)?
            {
                return Err(changed());
            }
            Ok(())
        };
        // An open writer can change the new live contents without changing
        // the inode. Never move those edits away during recovery.
        check_live()?;
        let verified = (|| {
            if actual
                .as_ref()
                .zip(before)
                .is_some_and(|(a, b)| a.inode != b.inode || a.kind != b.kind)
                || !displaced()?
            {
                return Err(changed());
            }
            guard()
        })();
        if let Err(e) = verified {
            // Returning an original is allowed even if the app changed.
            // Recheck ownership at the rollback syscall as well.
            rename_rooted_guarded(root, name, temp, self.mode(), check_live)?;
            return Err(e);
        }
        Ok(())
    }
}

/// A disappearing skills CLI lock file cannot be recreated: Swap requires
/// an existing destination. Its unrelated entries must survive a late edit.
pub(super) fn write_json(
    root: &Path,
    name: &RepoPath,
    before: Option<&Attrs>,
    bytes: &[u8],
    original: Option<&[u8]>,
    guard: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let temp = sibling(name, "tmp");
    let staged = write_new(root, &temp, bytes, before.map_or(0o600, |a| a.mode & 0o777))?;
    let replacement = Replacement {
        root,
        temp: &temp,
        staged: &staged,
        name,
        before,
    };
    let matches = |at: &RepoPath| Ok(read(root, at, bytes.len() as u64)? == bytes);
    let result = replacement.apply(guard, matches, || match original {
        Some(old) => Ok(read(root, &temp, old.len() as u64)? == old),
        None => Ok(true),
    });
    // Only discard bytes still owned by this transaction. An edit to a
    // displaced file through an open descriptor needs a recovery copy.
    if let Some(current) = attrs(root, &temp)? {
        let expected = if current.kind != FileKind::File {
            return Err(changed());
        } else if current.inode == staged.inode {
            Some(bytes)
        } else if before.is_some_and(|old| old.inode == current.inode) {
            original.filter(|_| result.is_ok())
        } else {
            return Err(changed());
        };
        if let Some(expected) = expected
            && read(root, &temp, expected.len() as u64).as_deref() == Ok(expected)
        {
            remove_rooted_checked(root, &temp, &current)?;
        } else {
            let backup = retain(root, &temp, &current, name)?;
            return Err(changed().with_detail(serde_json::json!({
                "reason": "skill_changed", "backups": [backup],
            })));
        }
    }
    result
}

/// Walk a safety clone without following links. Its top-level attributes
/// alone cannot identify an edit inside a nested directory.
fn inventory(root: &Path, dir: &RepoPath) -> Result<Vec<(RepoPath, Attrs)>> {
    let opts = WalkOptions {
        start: Some(dir.clone()),
        ..Default::default()
    };
    walk_with(root, &opts, &|_, _| true).collect()
}

/// Remove only the entries actually staged or inventoried, children first.
/// An unrecognized entry keeps its parent from being removed.
fn remove_files(
    root: &Path,
    dir: &RepoPath,
    expected: &Attrs,
    files: &[(RepoPath, Attrs)],
) -> Result<()> {
    if !same_entry(root, dir, expected)? {
        return Err(changed());
    }
    for (file, identity) in files.iter().rev() {
        remove_rooted_checked(root, file, identity)?;
    }
    remove_rooted_checked(root, dir, expected)
}

pub(super) fn publish(
    home: &Path,
    agent: &'static str,
    dir: &RepoPath,
    before: Option<&Attrs>,
    known: Option<&Hashes>,
    changes: &mut Changes,
    guard: &dyn Fn() -> Result<()>,
) -> Result<()> {
    guard()?;
    if before.is_none() {
        let (parent, _) = dir
            .as_str()
            .rsplit_once('/')
            .expect("managed skill directory");
        mkdir_rooted(home, &path(parent), 0o700, true)?;
    }
    let keep = before.is_some() && known.is_none();
    let stage = sibling(dir, if keep { "backup" } else { "stage" });
    mkdir_rooted(home, &stage, 0o700, false)?;
    let staged = attrs_of(home, &stage)?;
    if staged.kind != FileKind::Dir || list_dir(home, Some(&stage)).next().is_some() {
        return Err(changed());
    }
    let mut safety = None;
    let mut cloned = Vec::new();
    let mut written = Vec::new();
    let mut old_files = Vec::new();
    let result = (|| {
        for &(name, text) in FILES {
            let file = path(format!("{stage}/{name}"));
            let identity = write_new(home, &file, text.as_bytes(), 0o600)?;
            written.push((file, identity));
        }
        if keep {
            // The pre-swap clone protects the original through a failure.
            // The actual displaced directory captures late edits too.
            let snapshot = sibling(dir, "backup-initial");
            let inode = clone_sibling_rooted(home, dir, &snapshot)?;
            let identity = attrs_of(home, &snapshot)?;
            if identity.kind != FileKind::Dir || identity.inode != inode {
                return Err(changed());
            }
            safety = Some((snapshot.clone(), identity));
            cloned = inventory(home, &snapshot)?;
        }
        let embedded = super::embedded_hashes();
        let replacement = Replacement {
            root: home,
            temp: &stage,
            staged: &staged,
            name: dir,
            before,
        };
        replacement.apply(
            &|| {
                if let Some((snapshot, identity)) = &safety
                    && (attrs(home, snapshot)?.as_ref() != Some(identity)
                        || inventory(home, snapshot)? != cloned)
                {
                    return Err(changed());
                }
                guard()
            },
            |at| Ok(hashes(home, at, &embedded)?.as_ref() == Some(&embedded)),
            || {
                if let Some(expected) = known {
                    old_files = list_dir(home, Some(&stage)).collect::<Result<_>>()?;
                    return Ok(hashes(home, &stage, expected)?.as_ref() == Some(expected));
                }
                Ok(true)
            },
        )?;
        changes.updated.push(agent);
        if let Some(old) = before {
            if let Some((snapshot, identity)) = &safety {
                if !same_entry(home, &stage, old)? {
                    return Err(changed());
                }
                remove_files(home, snapshot, identity, &cloned)?;
                changes.backups.push(format!("~/{stage}"));
            } else {
                remove_files(home, &stage, old, &old_files)?;
            }
        }
        Ok(())
    })();
    // Record only verified recovery paths, even when an earlier copy failed.
    // A failed exchange may leave either the payload or the original here.
    if let Err(e) = result {
        if let Some((snapshot, identity)) = safety
            && same_entry(home, &snapshot, &identity).unwrap_or(false)
        {
            changes.backups.push(format!("~/{snapshot}"));
        }
        let remaining = if same_entry(home, &stage, &staged)? {
            if remove_files(home, &stage, &staged, &written).is_ok() {
                return Err(e);
            }
            Some(&staged)
        } else {
            before
        };
        if let Some(owner) = remaining
            && same_entry(home, &stage, owner)?
        {
            changes.backups.push(if keep {
                format!("~/{stage}")
            } else {
                retain(home, &stage, owner, dir)?
            });
        }
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn a_staged_edit_during_backup_verification_cannot_drop_other_entries() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let name = path("lock.json");
        let original = br#"{"skills":{"git-strata":{},"keep":{}}}"#;
        let before = write_new(root, &name, original, 0o600).unwrap();
        let result = write_json(
            root,
            &name,
            Some(&before),
            br#"{"skills":{"keep":{}}}"#,
            Some(original),
            &|| {
                if same_entry(root, &name, &before)? {
                    let file = root
                        .read_dir()
                        .unwrap()
                        .flatten()
                        .find(|e| {
                            e.file_name()
                                .to_string_lossy()
                                .starts_with(".lock.json.tmp-")
                        })
                        .unwrap();
                    fs::write(file.path(), br#"{"skills":{"lost":{}}}"#).unwrap();
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(root.join("lock.json")).unwrap(), original);
    }

    #[test]
    fn an_atomic_lock_edit_in_the_last_interval_stays_live() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let name = path("lock.json");
        let temp = path("stage");
        let live = root.join(name.as_str());
        let old = br#"{"skills":{"git-strata":{}}}"#;
        let new = br#"{"skills":{"git-strata":{},"added":{}}}"#;
        let edited = br#"{"skills":{}}"#;
        let before = write_new(root, &name, old, 0o600).unwrap();
        let staged = write_new(root, &temp, edited, 0o600).unwrap();
        let replacement = Replacement {
            root,
            temp: &temp,
            staged: &staged,
            name: &name,
            before: Some(&before),
        };
        // An editor saves by rename between the final check and the swap.
        fs::write(root.join("new"), new).unwrap();
        fs::rename(root.join("new"), &live).unwrap();
        strata_apfs::rename_rooted(root, &temp, &name, RenameMode::Swap).unwrap();
        let result = replacement.finish(
            &|| Ok(()),
            |at| Ok(read(root, at, 1024)? == edited),
            || Ok(read(root, &temp, 1024)? == old),
        );
        assert_eq!(result.unwrap_err().code, Code::Busy);
        assert_eq!(fs::read(live).unwrap(), new);
        assert!(same_entry(root, &temp, &staged).unwrap());
    }

    #[test]
    fn a_link_displaced_inside_the_swap_is_restored_before_cleanup() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let name = path("git-strata");
        let temp = path("stage");
        let live = root.join("git-strata");
        fs::create_dir(&live).unwrap();
        fs::create_dir(root.join("stage")).unwrap();
        let before = attrs_of(root, &name).unwrap();
        let staged = attrs_of(root, &temp).unwrap();
        let replacement = Replacement {
            root,
            temp: &temp,
            staged: &staged,
            name: &name,
            before: Some(&before),
        };
        // Model the interval after the last successful guard. APFS will
        // exchange a directory and a symlink without following the link.
        fs::rename(&live, root.join("original")).unwrap();
        symlink("original", &live).unwrap();
        strata_apfs::rename_rooted(root, &temp, &name, RenameMode::Swap).unwrap();
        let result = replacement.finish(&|| Ok(()), |_| Ok(true), || Ok(true));
        assert_eq!(result.unwrap_err().code, Code::Busy);
        assert_eq!(fs::read_link(&live).unwrap(), Path::new("original"));
        assert!(same_entry(root, &temp, &staged).unwrap());
    }
}
