//! Private restart locators. I derive all names from typed identifiers and
//! keep a held descriptor for every parent through publication and retirement.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, TryLockError};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use strata_types::{BlobId, Code, PlanId, RepoName, RunId, SessionId};

use super::edition::{Dir, digest, same, write::Writes};
use super::format::{Projection, corrupt, identity};
use super::vault::{changed, error, io_error, unsafe_root};
use super::{Binding, DirectoryGuard, framed_hash};
use crate::{Result, startup::Core};

pub(super) const CAPACITY: usize = 256;
pub(super) const LIFETIME: Duration = Duration::from_secs(14 * 86400);
const MAX_BYTES: usize = 64 * 1024;
const VERSION: u8 = 1;

fn stamp(domain: &[u8], key: &[u8], guard: &DirectoryGuard) -> Result<BlobId> {
    let birth = guard
        .birth
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| identity())?;
    digest(&framed_hash(&[
        domain,
        key,
        &guard.volume,
        &guard.file_id.to_be_bytes(),
        &birth.as_secs().to_be_bytes(),
        &birth.subsec_nanos().to_be_bytes(),
    ]))
}

pub(super) fn binding_id(binding: &Binding) -> Result<BlobId> {
    stamp(
        b"memory.pending.repo.v1",
        binding.key().as_bytes(),
        &binding.guard,
    )
}

/// Capture this once when opening the store, never on the offer path.
/// A replacement at the same path must invalidate even queued work.
pub(super) struct Root {
    pub(super) dir: Dir,
    id: BlobId,
}

impl Root {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let dir = Dir::root(path)?;
        let guard = DirectoryGuard::from_dir(&dir.fd).ok_or_else(identity)?;
        let id = stamp(
            b"memory.pending.root.v1",
            path.as_os_str().as_bytes(),
            &guard,
        )?;
        Ok(Self { dir, id })
    }

    fn check(&self, core: &Core) -> Result<()> {
        let catalog = core.snapshot()?;
        let path = core.store.root();
        if catalog.config.paths.root != path || !std::ptr::eq(catalog, core.catalog.current()) {
            return Err(changed());
        }
        same(&self.dir.fd, &Dir::root(path)?.fd)?;
        let memory = path.join("memory");
        for (name, git) in &catalog.gits {
            for checkout in [catalog.config.repos[name].path.as_path(), git.common_dir()] {
                if memory.starts_with(checkout) || checkout.starts_with(&memory) {
                    return Err(unsafe_root());
                }
            }
        }
        // An edit awaiting reload cannot redirect or authorize work. Read
        // only to compare the source hash, never to select a root or repo.
        let source = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
            .open(&core.opts.config_file)
            .map_err(|_| changed())?;
        let meta = source.metadata().map_err(|_| changed())?;
        if !meta.is_file() || meta.len() > u64::from(u32::MAX) {
            return Err(changed());
        }
        let mut bytes = Vec::new();
        source
            .take(meta.len() + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| changed())?;
        if bytes.len() as u64 != meta.len()
            || crate::reload::source_hash(&bytes).map_err(|_| changed())? != catalog.hash
            || !std::ptr::eq(catalog, core.catalog.current())
        {
            return Err(changed());
        }
        Ok(())
    }
}

/// Positive list only. No checkout paths, source text, proposed notes or
/// write progress. A retry verifies the entire source again.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Locator {
    version: u8,
    pub(super) run: RunId,
    pub(super) plan: PlanId,
    pub(super) session: SessionId,
    pub(super) created: SystemTime,
    root: BlobId,
    pub(super) repos: BTreeMap<RepoName, BlobId>,
}

impl Locator {
    pub(super) fn capture<'a>(
        catalog: &crate::catalog::Catalog,
        root: &Root,
        run: RunId,
        plan: PlanId,
        session: SessionId,
        names: impl IntoIterator<Item = &'a RepoName>,
        created: SystemTime,
    ) -> Result<Self> {
        let mut repos = BTreeMap::new();
        // Bound work before cloning even a very large catalog key.
        let mut left = MAX_BYTES;
        for name in names {
            left = left
                .checked_sub(name.as_str().len() + 64)
                .ok_or_else(too_large)?;
            let binding = catalog.gits.binding(name).ok_or_else(identity)?;
            if repos.insert(name.clone(), binding_id(binding)?).is_some() {
                return Err(identity());
            }
        }
        if repos.is_empty() {
            return Err(identity());
        }
        let locator = Self {
            version: VERSION,
            run,
            plan,
            session,
            created,
            root: root.id.clone(),
            repos,
        };
        locator.bytes()?;
        Ok(locator)
    }

    pub(super) fn name(&self) -> String {
        let id = framed_hash(&[
            b"memory.pending.v1",
            self.run.as_str().as_bytes(),
            self.plan.as_str().as_bytes(),
        ]);
        format!("{id}.json")
    }

    fn bytes(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(|_| corrupt())?;
        if bytes.len() > MAX_BYTES {
            return Err(too_large());
        }
        Ok(bytes)
    }

    pub(super) fn bindings(&self, core: &Core) -> Result<BTreeMap<RepoName, Binding>> {
        let catalog = core.snapshot()?;
        self.repos
            .iter()
            .map(|(name, id)| {
                let binding = catalog.gits.binding(name).ok_or_else(identity)?;
                if binding_id(binding)? != *id {
                    return Err(identity());
                }
                Ok((name.clone(), binding.clone()))
            })
            .collect()
    }
}

fn too_large() -> strata_types::StrataError {
    error(Code::TooLarge, "memory_read_limit")
}

fn sync(file: &File) -> Result<()> {
    strata_apfs::full_fsync(file).map_err(|_| error(Code::Unknown, "memory_io"))
}

pub(super) struct Record {
    pub(super) name: String,
    pub(super) locator: Locator,
    file: File,
    bytes: Vec<u8>,
}

pub(super) struct Pending<'a> {
    core: &'a Core,
    root: &'a Root,
    memory: Dir,
    version: Dir,
    files: Dir,
    pub(super) names: BTreeSet<String>,
}

impl<'a> Pending<'a> {
    /// A restart with nothing to recover creates nothing. Use the same
    /// spelling, owner, ACL, volume and link checks as the vault reader.
    pub(super) fn open(core: &'a Core, root: &'a Root, create: bool) -> Result<Option<Self>> {
        root.check(core)?;
        let child = |parent: &Dir, name: &str| match parent.child(name)? {
            None if create => parent.mkdir(name, true).map(Some),
            existing => Ok(existing),
        };
        let Some(memory) = child(&root.dir, "memory")? else {
            return Ok(None);
        };
        let Some(version) = child(&memory, "v1")? else {
            return Ok(None);
        };
        let Some(files) = child(&version, "pending")? else {
            return Ok(None);
        };
        files.fd.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => error(Code::Busy, "memory_locked"),
            TryLockError::Error(e) => io_error(e),
        })?;
        let names = files.names(CAPACITY)?;
        let pending = Self {
            core,
            root,
            memory,
            version,
            files,
            names,
        };
        pending.check()?;
        if create {
            // A prior attempt could have lost any one of these syncs.
            for dir in [&pending.files, &pending.version, &pending.memory, &root.dir] {
                sync(&dir.fd)?;
            }
        }
        Ok(Some(pending))
    }

    fn check(&self) -> Result<()> {
        self.root.check(self.core)?;
        same(&self.memory.fd, &self.root.dir.dir("memory")?.fd)?;
        same(&self.version.fd, &self.memory.dir("v1")?.fd)?;
        same(&self.files.fd, &self.version.dir("pending")?.fd)
    }

    /// Count every directory entry against the limit, including an
    /// unrecognized file. Never replace a prior observation or reset its age.
    pub(super) fn save(
        &mut self,
        item: &Locator,
        staged: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let name = item.name();
        if self.names.len() >= CAPACITY {
            return Err(error(Code::Busy, "memory_queue_full"));
        }
        if item.root != self.root.id {
            return Err(identity());
        }
        item.bindings(self.core)?;
        self.check()?;
        let bytes = item.bytes()?;
        let temp = format!(".{name}.tmp");
        // Even an interrupted creation consumes one slot. A validated
        // temporary file can be discarded by the rotation, never promoted.
        self.names.insert(temp.clone());
        let file = Writes(&mut |_| Ok(())).create(&self.files, &temp, 0o600, &bytes)?;
        staged()?;
        self.check()?;
        let (held, actual) = self.files.read(&temp, 0o600, MAX_BYTES as u64)?;
        same(&file, &held)?;
        if actual != bytes {
            return Err(changed());
        }
        {
            let _commit = self.core.commit.try_lock().map_err(|_| changed())?;
            if !std::ptr::eq(self.core.snapshot()?, self.core.catalog.current()) {
                return Err(changed());
            }
            self.files
                .rename(&temp, &self.files, &name, libc::RENAME_EXCL)?;
        }
        sync(&self.files.fd)?;
        self.names.remove(&temp);
        self.names.insert(name);
        Ok(())
    }

    pub(super) fn read(&self, name: &str) -> Result<Record> {
        let final_name = name
            .strip_prefix('.')
            .and_then(|n| n.strip_suffix(".tmp"))
            .unwrap_or(name);
        digest(final_name.strip_suffix(".json").ok_or_else(corrupt)?)?;
        let (file, bytes) = self.files.read(name, 0o600, MAX_BYTES as u64)?;
        let locator: Locator = serde_json::from_slice(&bytes).map_err(|_| corrupt())?;
        if locator.version != VERSION {
            return Err(error(Code::Unsupported, "memory_schema"));
        }
        if locator.repos.is_empty() || locator.name() != final_name || locator.bytes()? != bytes {
            return Err(corrupt());
        }
        if locator.root != self.root.id {
            return Err(identity());
        }
        Ok(Record {
            name: name.to_owned(),
            file,
            bytes,
            locator,
        })
    }

    pub(super) fn confirm(&self, record: &Record) -> Result<()> {
        self.check()?;
        let (file, bytes) = self.files.read(&record.name, 0o600, MAX_BYTES as u64)?;
        same(&record.file, &file)?;
        if record.bytes != bytes {
            return Err(changed());
        }
        Ok(())
    }

    /// A completed member may now be busy with another plan. Verify the
    /// entry without taking its lock. A second edition, stage or old pointer
    /// still needs the locked recovery path. Sync both possible switch
    /// parents in case an earlier first install lost its directory sync.
    pub(super) fn accounted(&self, name: &RepoName, next: &Projection) -> Result<bool> {
        let Some(edition) = super::vault::read(self.core, name, &next.binding)? else {
            return Ok(false);
        };
        if !edition.entries.contains(&next.entry) {
            return Ok(false);
        }
        self.check()?;
        let repos = self.version.dir("repos")?;
        let key = next.binding.key();
        let repo = repos.dir(key)?;
        let revisions = repo.dir("editions")?.names(2)?;
        if repo.names(5)?.len() != 3
            || revisions.len() != 1
            || !revisions.contains(edition.revision())
        {
            return Ok(false);
        }
        sync(&repo.fd)?;
        sync(&repos.fd)?;
        if repo.read("CURRENT", 0o600, 64)?.1 != edition.revision().as_bytes() {
            return Err(changed());
        }
        same(&repo.fd, &repos.dir(key)?.fd)?;
        same(&repos.fd, &self.version.dir("repos")?.fd)?;
        self.check()?;
        Ok(true)
    }

    pub(super) fn remove(&mut self, record: &Record) -> Result<()> {
        self.confirm(record)?;
        {
            let _commit = self.core.commit.try_lock().map_err(|_| changed())?;
            if !std::ptr::eq(self.core.snapshot()?, self.core.catalog.current()) {
                return Err(changed());
            }
            self.files.unlink(&record.name, false)?;
        }
        sync(&self.files.fd)?;
        self.names.remove(&record.name);
        Ok(())
    }
}
