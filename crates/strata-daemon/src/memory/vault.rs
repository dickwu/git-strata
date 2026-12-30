//! One private vault per catalog binding. Readers never create a directory,
//! acquire a lock, repair a pointer or select a revision by enumeration.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use serde_json::json;
use strata_gitio::Git;
use strata_types::{BlobId, Code, Config, RepoName, StrataError};

use super::edition::{Dir, Image, digest, same};
use super::format::{Edition, corrupt, identity};
use super::{Binding, framed_hash};
use crate::{Result, catalog::Catalog, startup::Core};

pub(super) fn error(code: Code, reason: &str) -> StrataError {
    StrataError::new(code, "project memory is unavailable").with_detail(json!({"reason":reason}))
}

pub(super) fn io_error(_: io::Error) -> StrataError {
    error(Code::Unknown, "memory_io")
}

pub(super) fn unsafe_root() -> StrataError {
    error(Code::InvalidInput, "memory_root")
}

pub(super) fn changed() -> StrataError {
    error(Code::Drift, "memory_changed")
}

/// Keep the whole route pinned. Moving a vault intact under a replacement
/// parent must invalidate both a read and a pending directory rename.
struct Parents {
    memory: Dir,
    version: Dir,
    repos: Dir,
}

impl Parents {
    fn open(root: &Dir) -> Result<Option<Self>> {
        let Some(memory) = root.child("memory")? else {
            return Ok(None);
        };
        let Some(version) = memory.child("v1")? else {
            return Ok(None);
        };
        let Some(repos) = version.child("repos")? else {
            return Ok(None);
        };
        Ok(Some(Self {
            memory,
            version,
            repos,
        }))
    }

    fn confirm(&self, root: &Dir) -> Result<()> {
        same(&self.memory.fd, &root.dir("memory")?.fd)?;
        same(&self.version.fd, &self.memory.dir("v1")?.fd)?;
        same(&self.repos.fd, &self.version.dir("repos")?.fd)
    }
}

/// One reserved slot per binding and parent, even across restarts. A name
/// with a matching prefix is never sufficient authority for cleanup.
fn stage_name(parent: &Dir, binding: &Binding) -> Result<String> {
    let inode = parent.fd.metadata().map_err(io_error)?.ino();
    let birth = binding
        .guard
        .birth
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| identity())?;
    let nonce = framed_hash(&[
        b"memory.stage.v1",
        binding.key().as_bytes(),
        &binding.guard.volume,
        &binding.guard.file_id.to_be_bytes(),
        &birth.as_secs().to_be_bytes(),
        &birth.subsec_nanos().to_be_bytes(),
        &inode.to_be_bytes(),
    ]);
    Ok(format!(".stage-{nonce}"))
}

struct Target<'a> {
    core: &'a Core,
    catalog: &'a Catalog,
    repo: &'a RepoName,
    binding: &'a Binding,
    root: Dir,
}

impl<'a> Target<'a> {
    fn open(core: &'a Core, repo: &'a RepoName, binding: &Binding) -> Result<Self> {
        let catalog = core.snapshot().map_err(|_| changed())?;
        let root = &catalog.config.paths.root;
        if root != core.store.root() || !std::ptr::eq(catalog, core.catalog.current()) {
            return Err(changed());
        }
        let memory = root.join("memory");
        for (name, git) in &catalog.gits {
            for path in [catalog.config.repos[name].path.as_path(), git.common_dir()] {
                if path.starts_with(&memory) || memory.starts_with(path) {
                    return Err(unsafe_root());
                }
            }
        }
        let binding = Binding::checked(core, catalog, repo)
            .filter(|b| *b == binding)
            .ok_or_else(identity)?;
        let this = Self {
            core,
            catalog,
            repo,
            binding,
            root: Dir::root(root)?,
        };
        this.current()?;
        Ok(this)
    }

    fn current(&self) -> Result<()> {
        if !std::ptr::eq(self.catalog, self.core.catalog.current()) {
            return Err(changed());
        }
        Ok(())
    }

    fn recheck(&self) -> Result<()> {
        if Binding::checked(self.core, self.catalog, self.repo) != Some(self.binding) {
            return Err(identity());
        }
        self.confirm_root()?;
        self.current()
    }

    fn confirm_root(&self) -> Result<()> {
        self.current()?;
        same(&self.root.fd, &Dir::root(self.core.store.root())?.fd)
    }

    fn confirm(&self, parents: &Parents, repo: &Repo, name: &str) -> Result<()> {
        self.confirm_root()?;
        repo.confirm(&self.root, parents, name)?;
        self.current()
    }
}

struct Pointer {
    file: File,
    revision: BlobId,
}

impl Pointer {
    fn read(dir: &Dir, name: &str) -> Result<Self> {
        // CURRENT has exactly one representation, including its length.
        let (file, bytes) = dir.read(name, 0o600, 64).map_err(|e| {
            if e.code == Code::TooLarge {
                corrupt()
            } else {
                e
            }
        })?;
        let revision = digest(std::str::from_utf8(&bytes).map_err(|_| corrupt())?)?;
        Ok(Self { file, revision })
    }

    fn confirm(&self, dir: &Dir, name: &str) -> Result<()> {
        let other = Self::read(dir, name)?;
        if self.revision != other.revision {
            return Err(changed());
        }
        same(&self.file, &other.file)
    }
}

struct Repo {
    dir: Dir,
    lock: File,
    editions: Dir,
    stage: String,
}

impl Repo {
    fn lock_file(dir: &Dir) -> Result<File> {
        let lock = dir.file(".lock", 0o600)?;
        if lock.metadata().map_err(io_error)?.len() != 0 {
            return Err(corrupt());
        }
        Ok(lock)
    }

    fn open(dir: Dir, binding: &Binding, lock: File) -> Result<Self> {
        let stage = stage_name(&dir, binding)?;
        let editions = dir.dir("editions")?;
        Ok(Self {
            dir,
            lock,
            editions,
            stage,
        })
    }

    fn contents(&self) -> Result<BTreeSet<String>> {
        let names = self.dir.names(5)?;
        if names.iter().any(|s| {
            !matches!(s.as_str(), ".lock" | "CURRENT" | "editions" | ".next") && s != &self.stage
        }) {
            return Err(corrupt());
        }
        Ok(names)
    }

    fn confirm(&self, root: &Dir, parents: &Parents, name: &str) -> Result<()> {
        parents.confirm(root)?;
        let dir = parents.repos.dir(name)?;
        same(&self.dir.fd, &dir.fd)?;
        same(&self.lock, &Self::lock_file(&dir)?)?;
        same(&self.editions.fd, &dir.dir("editions")?.fd)
    }

    fn load(&self, binding: &Binding, pointer: &Pointer) -> Result<Edition> {
        let revision = pointer.revision.as_str();
        let dir = self.editions.dir(revision)?;
        let image = Image::open(dir, false)?;
        let result = image.validate(binding, revision)?;
        image.confirm(&self.editions, revision)?;
        Ok(result)
    }

    fn snapshot(&self, binding: &Binding) -> Result<(Pointer, Edition)> {
        self.snapshot_at(binding, None)
    }

    fn snapshot_at(&self, binding: &Binding, expected: Option<&str>) -> Result<(Pointer, Edition)> {
        let pointer = Pointer::read(&self.dir, "CURRENT")?;
        if expected.is_some_and(|revision| revision != pointer.revision.as_str()) {
            return Err(changed());
        }
        let result = (|| {
            self.contents()?;
            for name in self.editions.names(2)? {
                digest(&name)?;
            }
            self.load(binding, &pointer)
        })();
        // A concurrent retire can make any earlier open fail. Discard its
        // result (including an apparent corruption) if the pointer changed.
        pointer.confirm(&self.dir, "CURRENT")?;
        Ok((pointer, result?))
    }
}

/// Read only the edition selected by CURRENT for a previously scoped binding.
/// An absent repository is empty. A visible repository without a pointer is
/// damaged. Rotation invalidates the snapshot and returns drift.
pub fn read(core: &Core, name: &RepoName, binding: &Binding) -> Result<Option<Edition>> {
    let _pin = core.admit();
    let target = Target::open(core, name, binding)?;
    let Some(parents) = Parents::open(&target.root)? else {
        target.recheck()?;
        return Ok(None);
    };
    let Some(dir) = parents.repos.child(binding.key())? else {
        target.recheck()?;
        parents.confirm(&target.root)?;
        return Ok(None);
    };
    let lock = Repo::lock_file(&dir)?;
    let repo = Repo::open(dir, binding, lock)?;
    let (pointer, edition) = repo.snapshot(binding)?;
    target.recheck()?;
    target.confirm(&parents, &repo, binding.key())?;
    pointer.confirm(&repo.dir, "CURRENT")?;
    Ok(Some(edition))
}

/// A local inspection has no Core, instance lock or writer. The CLI supplies
/// the already scoped name. Only the configured checkout determines the key.
pub struct Inspection {
    pub edition: Option<Edition>,
    pub cleanup: bool,
}

fn local_root(config: &Config) -> Result<Dir> {
    let memory = config.paths.root.join("memory");
    if config
        .repos
        .values()
        .any(|r| r.path.starts_with(&memory) || memory.starts_with(&r.path))
    {
        return Err(unsafe_root());
    }
    Dir::root(&config.paths.root)
}

/// Check the private root without enumerating repositories or reading pending
/// contents. A full queue or one unchanged through the expiry window merits
/// inspection. An absent memory tree is normal.
pub fn inspect_root(config: &Config) -> Result<()> {
    let root = local_root(config)?;
    let Some(memory) = root.child("memory")? else {
        return Ok(());
    };
    if memory.names(2)?.iter().any(|name| name != "v1") {
        return Err(error(Code::Unsupported, "memory_schema"));
    }
    if let Some(version) = memory.child("v1")? {
        if version
            .names(2)?
            .iter()
            .any(|name| !matches!(name.as_str(), "repos" | "pending"))
        {
            return Err(corrupt());
        }
        version.child("repos")?;
        if let Some(pending) = version.child("pending")? {
            let count = pending.names(256)?.len();
            let modified = pending
                .fd
                .metadata()
                .and_then(|m| m.modified())
                .map_err(io_error)?;
            if count == 256
                || (count > 0
                    && modified
                        .elapsed()
                        .is_ok_and(|age| age >= Duration::from_secs(14 * 86400)))
            {
                return Err(error(Code::Busy, "memory_backlog"));
            }
        }
        same(&version.fd, &memory.dir("v1")?.fd)?;
    }
    same(&memory.fd, &root.dir("memory")?.fd)?;
    same(&root.fd, &Dir::root(&config.paths.root)?.fd)
}

/// Reuse the daemon's complete, descriptor-relative verifier. The optional
/// (key, revision) from discovery are assertions, never names to open.
pub fn inspect_local(
    config: &Config,
    name: &RepoName,
    expected: Option<(&str, &str)>,
) -> Result<Inspection> {
    let path = &config.repos.get(name).ok_or_else(identity)?.path;
    let root = local_root(config)?;
    let capture = || {
        crate::startup::check_realpath(name, path).map_err(|_| identity())?;
        let git = Git::open(path).map_err(|_| identity())?;
        let memory = config.paths.root.join("memory");
        if git.common_dir().starts_with(&memory) || memory.starts_with(git.common_dir()) {
            return Err(unsafe_root());
        }
        Binding::capture(&git).ok_or_else(identity)
    };
    let binding = capture()?;
    if expected.is_some_and(|(key, _)| key != binding.key()) {
        return Err(identity());
    }
    let recheck = || {
        if capture()? != binding {
            return Err(identity());
        }
        same(&root.fd, &Dir::root(&config.paths.root)?.fd)
    };
    let mut result = Inspection {
        edition: None,
        cleanup: false,
    };
    let Some(parents) = Parents::open(&root)? else {
        recheck()?;
        return Ok(result);
    };
    if expected.is_none() {
        let reservation = stage_name(&parents.repos, &binding)?;
        result.cleanup = parents.repos.child(&reservation)?.is_some();
    }
    let Some(dir) = parents.repos.child(binding.key())? else {
        recheck()?;
        parents.confirm(&root)?;
        return Ok(result);
    };
    let lock = Repo::lock_file(&dir)?;
    let repo = Repo::open(dir, &binding, lock)?;
    let (pointer, edition) = repo.snapshot_at(&binding, expected.map(|(_, revision)| revision))?;
    if expected.is_none() {
        let names = repo.contents()?;
        result.cleanup |= names.contains(".next")
            || names.contains(&repo.stage)
            || repo.editions.names(2)?.len() > 1;
    }
    recheck()?;
    repo.confirm(&root, &parents, binding.key())?;
    pointer.confirm(&repo.dir, "CURRENT")?;
    result.edition = Some(edition);
    Ok(result)
}

#[cfg(feature = "test-seams")]
pub use super::edition::write::Step;
pub(super) use writer::publish;
#[cfg(feature = "test-seams")]
pub use writer::publish as publish_for_test;

mod writer {
    use std::fs::TryLockError;

    use super::*;
    use crate::memory::{
        edition::write::{Step, Writes},
        format::Projection,
        retention,
    };

    fn busy() -> StrataError {
        error(Code::Busy, "memory_locked")
    }

    fn lock(file: &File) -> Result<()> {
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => busy(),
            TryLockError::Error(e) => io_error(e),
        })
    }

    struct Writer<'a> {
        target: Target<'a>,
        parents: Parents,
        repo: Repo,
        location: String,
    }

    impl<'a> Writer<'a> {
        fn acquire(target: Target<'a>, next: &Projection, writes: &mut Writes<'_>) -> Result<Self> {
            target.confirm_root()?;
            let parents = match Parents::open(&target.root)? {
                Some(parents) => parents,
                None => {
                    let memory = target.root.mkdir("memory", true)?;
                    let version = memory.mkdir("v1", true)?;
                    let repos = version.mkdir("repos", true)?;
                    Parents {
                        memory,
                        version,
                        repos,
                    }
                }
            };
            let repos = &parents.repos;
            let key = target.binding.key();
            // A directory lock covers bootstrap and a replaced .lock while
            // another writer still owns the original inode. It is per repo.
            let (dir, location) = match repos.child(key)? {
                Some(dir) => {
                    lock(&dir.fd)?;
                    (dir, key.to_owned())
                }
                None => {
                    // A previous creator may have lost any one of these syncs.
                    writes.sync(&parents.version.fd)?;
                    writes.sync(&parents.memory.fd)?;
                    writes.sync(&target.root.fd)?;
                    let initial = stage_name(repos, target.binding)?;
                    // Refuse a new reservation before allocating the first
                    // stage. An interrupted one may need cleanup to make room.
                    if repos.child(&initial)?.is_none() {
                        let value = retention::insert(None, next.clone())?.ok_or_else(corrupt)?;
                        writes.space(repos, &value)?;
                    }
                    let reservation = repos.mkdir(&initial, true);
                    if let Some(winner) = repos.child(key)? {
                        // Verify and lock the winner before touching any
                        // residue from the losing reservation.
                        drop(reservation);
                        lock(&winner.fd)?;
                        (winner, key.to_owned())
                    } else {
                        let stage = reservation?;
                        lock(&stage.fd)?;
                        same(&stage.fd, &repos.dir(&initial)?.fd)?;
                        (stage, initial)
                    }
                }
            };
            let first = location != key;
            let file = if first && dir.names(5)?.is_empty() {
                writes.create(&dir, ".lock", 0o600, &[])?
            } else {
                Repo::lock_file(&dir)?
            };
            lock(&file)?;
            same(&file, &Repo::lock_file(&dir)?)?;
            if first && dir.names(5)?.len() == 1 {
                dir.mkdir("editions", false)?;
            }
            let repo = Repo::open(dir, target.binding, file)?;
            let this = Self {
                target,
                parents,
                repo,
                location,
            };
            this.guard(None)?;
            Ok(this)
        }

        fn first(&self) -> bool {
            self.location != self.target.binding.key()
        }

        fn guard(&self, pointer: Option<&Pointer>) -> Result<()> {
            self.target
                .confirm(&self.parents, &self.repo, &self.location)?;
            if self.first()
                && self
                    .parents
                    .repos
                    .child(self.target.binding.key())?
                    .is_some()
            {
                return Err(changed());
            }
            if let Some(p) = pointer {
                p.confirm(&self.repo.dir, "CURRENT")?;
            }
            Ok(())
        }

        fn discard_reservation(&self, head: &Pointer, writes: &mut Writes<'_>) -> Result<()> {
            let repos = &self.parents.repos;
            let name = stage_name(repos, self.target.binding)?;
            if let Some(left) = repos.child(&name)? {
                lock(&left.fd)?;
                if !left.names(1)?.is_empty() {
                    return Err(corrupt());
                }
                writes.before(Step::Unlink)?;
                self.guard(Some(head))?;
                same(&left.fd, &repos.dir(&name)?.fd)?;
                repos.unlink(&name, true)?;
                writes.sync(&repos.fd)?;
            }
            Ok(())
        }

        /// Never promote leftover work. Only a validated, durable head can
        /// authorize retirement in an initialized repo. Before first use the
        /// entire private directory is unpublished, including any CURRENT.
        fn clean(&self, live: Option<&Pointer>, writes: &mut Writes<'_>) -> Result<()> {
            let repo = &self.repo;
            let names = repo.contents()?;
            let mut revisions = repo.editions.names(if live.is_some() { 2 } else { 1 })?;
            if let Some(head) = live {
                if !revisions.remove(head.revision.as_str()) {
                    return Err(changed());
                }
            } else if !self.first() || names.contains(".next") {
                return Err(corrupt());
            }
            let temp = if self.first() { "CURRENT" } else { ".next" };
            let staged = names.contains(&repo.stage);
            let has_pointer = names.contains(temp);
            if revisions.is_empty() && !staged && !has_pointer {
                return Ok(());
            }
            if revisions.len() > 1 || (staged && (!revisions.is_empty() || has_pointer)) {
                return Err(corrupt());
            }
            let guard = || self.guard(live);
            // This also settles a previously lost parent sync before cleanup.
            writes.sync(&self.parents.repos.fd)?;
            writes.sync(&repo.dir.fd)?;
            writes.sync(&repo.editions.fd)?;
            guard()?;
            let image = if let Some(other) = revisions.first() {
                digest(other)?;
                let image = Image::open(repo.editions.dir(other)?, false)?;
                image.validate(self.target.binding, other)?;
                if has_pointer {
                    let old = Pointer::read(&repo.dir, temp)?;
                    if old.revision.as_str() != other {
                        return Err(corrupt());
                    }
                    writes.before(Step::Unlink)?;
                    guard()?;
                    old.confirm(&repo.dir, temp)?;
                    repo.dir.unlink(temp, false)?;
                    writes.sync(&repo.dir.fd)?;
                }
                // A reader can only see sealed, complete editions. Move the
                // retiree out before making any directory writable.
                writes.before(Step::Retire)?;
                guard()?;
                image.confirm(&repo.editions, other)?;
                repo.editions
                    .rename(other, &repo.dir, &repo.stage, libc::RENAME_EXCL)?;
                writes.sync(&repo.editions.fd)?;
                writes.sync(&repo.dir.fd)?;
                image
            } else if staged {
                let image = Image::open(repo.dir.dir(&repo.stage)?, true)?;
                image.check_stage(self.target.binding)?;
                image
            } else {
                return Err(corrupt());
            };
            image.erase(&repo.dir, &repo.stage, writes, guard)
        }

        fn install(
            &mut self,
            old: Option<&Pointer>,
            value: &Edition,
            writes: &mut Writes<'_>,
        ) -> Result<()> {
            let repo = &self.repo;
            let revision = value.revision();
            let key = self.target.binding.key();
            writes.space(&repo.dir, value)?;
            self.guard(old)?;
            let stage = repo.dir.mkdir(&repo.stage, false)?;
            writes.build(&stage, value)?;
            writes.before(Step::InstallEdition)?;
            self.guard(old)?;
            same(&stage.fd, &repo.dir.dir(&repo.stage)?.fd)?;
            repo.dir
                .rename(&repo.stage, &repo.editions, revision, libc::RENAME_EXCL)?;
            writes.sync(&repo.editions.fd)?;
            writes.sync(&repo.dir.fd)?;

            let first = self.first();
            let name = if first { "CURRENT" } else { ".next" };
            let file = writes.create(&repo.dir, name, 0o600, revision.as_bytes())?;
            let next = Pointer {
                file,
                revision: digest(revision)?,
            };
            writes.sync(&repo.dir.fd)?;
            writes.before(if first {
                Step::InstallRepo
            } else {
                Step::Switch
            })?;
            // Verify the materialized bytes before making them discoverable.
            same(&stage.fd, &repo.editions.dir(revision)?.fd)?;
            repo.load(self.target.binding, &next)?;
            if let Some(previous) = old {
                repo.load(self.target.binding, previous)?;
            }
            let expected_revisions = 1 + usize::from(old.is_some());
            let names = repo.contents()?;
            if names.contains(&repo.stage)
                || names.contains(".next") != old.is_some()
                || repo.editions.names(2)?.len() != expected_revisions
            {
                return Err(changed());
            }
            self.target.recheck()?;
            self.guard(old)?;
            next.confirm(&repo.dir, name)?;
            {
                // The same short fence as catalog publication. No copying,
                // Git open, fsync or reclamation while holding this mutex.
                let _commit = self.target.core.commit.try_lock().map_err(|_| busy())?;
                self.target.current()?;
                let switch = if first {
                    let repos = &self.parents.repos;
                    repos.rename(&self.location, repos, key, libc::RENAME_EXCL)
                } else {
                    // SWAP requires the previous pointer to exist and keeps it
                    // as .next until the replacement is durable.
                    repo.dir
                        .rename(name, &repo.dir, "CURRENT", libc::RENAME_SWAP)
                };
                switch.map_err(|e| {
                    if e.code == Code::Unknown {
                        error(Code::Unknown, "memory_outcome_unknown")
                    } else {
                        e
                    }
                })?;
            }
            self.location = key.to_owned();
            let settled = (|| {
                writes.sync(if first {
                    &self.parents.repos.fd
                } else {
                    &repo.dir.fd
                })?;
                self.guard(Some(&next))?;
                if let Some(previous) = old {
                    previous.confirm(&repo.dir, ".next")?;
                }
                repo.load(self.target.binding, &next)?;
                self.guard(Some(&next))
            })();
            settled.map_err(|_| error(Code::Unknown, "memory_outcome_unknown"))?;
            self.clean(Some(&next), writes)
                .map_err(|_| error(Code::Unknown, "memory_cleanup"))
        }
    }

    /// Install one frozen projection, rechecking the worker's source before
    /// the pointer switch. Only fixtures can supply an external observer.
    pub fn publish(
        core: &Core,
        name: &RepoName,
        next: Projection,
        mut observer: impl FnMut(Step) -> io::Result<()>,
    ) -> Result<bool> {
        let _pin = core.admit();
        let target = Target::open(core, name, &next.binding)?;
        let mut writes = Writes(&mut observer);
        let mut writer = Writer::acquire(target, &next, &mut writes)?;
        let current = if writer.first() {
            None
        } else {
            Some(writer.repo.snapshot(writer.target.binding)?)
        };
        let (pointer, edition) = current
            .as_ref()
            .map(|(p, e)| (Some(p), Some(e)))
            .unwrap_or_default();
        let value = retention::insert(edition, next)?;
        if let Some(head) = pointer {
            writer.discard_reservation(head, &mut writes)?;
        }
        writer.clean(pointer, &mut writes)?;
        let Some(value) = value else {
            writer.guard(pointer)?;
            return Ok(false);
        };
        writer.install(pointer, &value, &mut writes)?;
        Ok(true)
    }
}
