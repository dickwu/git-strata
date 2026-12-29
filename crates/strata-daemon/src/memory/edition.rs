//! Descriptor-relative access to the closed v1 file set. I never resolve a
//! bundle path from a manifest. Even a retiring tree has a fixed depth.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use strata_types::{BlobId, Code, StrataError};

use super::Binding;
use super::format::{self, Edition, corrupt};
use super::retention::{MAX_ENTRIES, MAX_METADATA_BYTES, MAX_NOTE_BYTES};
use super::vault::{changed, error, io_error, unsafe_root};
use crate::Result;

const FLAGS: i32 = libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW;
const LEVELS: [&str; 3] = ["bundle", "wiki", "sources"];
const PREFIXES: [&str; 3] = ["", "wiki/", "wiki/sources/"];

fn limit() -> StrataError {
    error(Code::TooLarge, "memory_read_limit")
}

pub(super) fn digest(name: &str) -> Result<BlobId> {
    BlobId::try_from(name.to_owned()).map_err(|_| corrupt())
}

fn component(name: &str) -> Result<CString> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(unsafe_root());
    }
    CString::new(name).map_err(|_| unsafe_root())
}

pub(super) fn same(a: &File, b: &File) -> Result<()> {
    let a = a.metadata().map_err(io_error)?;
    let b = b.metadata().map_err(io_error)?;
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Err(changed());
    }
    Ok(())
}

fn volume(fd: &File) -> Result<libc::statfs> {
    let mut stats = std::mem::MaybeUninit::uninit();
    // SAFETY: the kernel initializes the statfs buffer on success.
    if unsafe { libc::fstatfs(fd.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    let stats = unsafe { stats.assume_init() };
    if stats.f_flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0 {
        return Err(unsafe_root());
    }
    Ok(stats)
}

/// Read the stored spelling, physical device (including volume groups) and
/// ACL presence together. A mode check alone misses extended ACL grants.
fn attributes(fd: &File, name: &[u8]) -> Result<u32> {
    const EXPECTED: u32 =
        libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_NAME | libc::ATTR_CMN_DEVID;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: EXPECTED | libc::ATTR_CMN_EXTENDED_SECURITY,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buf = [0u8; 8192];
    // SAFETY: both buffers and the descriptor live through the call.
    if unsafe {
        libc::fgetattrlist(
            fd.as_raw_fd(),
            (&mut request as *mut libc::attrlist).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            libc::FSOPT_RETURN_REALDEV,
        )
    } != 0
    {
        return Err(unsafe_root());
    }
    // Darwin packs a length, attribute_set_t, name attrreference and dev_t.
    // An absent ACL is omitted from the returned bitmap. Reject any ACL.
    let word = |at| u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap());
    let len = word(0) as usize;
    let start = 24 + word(24) as usize;
    let end = start + word(28) as usize;
    if word(4) != EXPECTED
        || len > buf.len()
        || start < 36
        || end > len
        || buf[start..end].strip_suffix(&[0]) != Some(name)
    {
        return Err(unsafe_root());
    }
    Ok(word(32))
}

fn owner() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

pub(super) struct Dir {
    pub(super) fd: File,
    device: u32,
}

impl Dir {
    pub(super) fn root(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(unsafe_root());
        }
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
            .open(path)
            .map_err(|_| unsafe_root())?;
        let mut actual = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes to this buffer.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, actual.as_mut_ptr()) } != 0
            || actual.split(|b| *b == 0).next() != Some(path.as_os_str().as_bytes())
        {
            return Err(unsafe_root());
        }
        let meta = fd.metadata().map_err(io_error)?;
        // The existing store root can be readable. Only its owner may modify it.
        if meta.uid() != owner() || meta.mode() & 0o7022 != 0 {
            return Err(unsafe_root());
        }
        volume(&fd)?;
        let device = attributes(&fd, path.file_name().ok_or_else(unsafe_root)?.as_bytes())?;
        Ok(Self { fd, device })
    }

    /// Inspect without following the leaf or opening a device. Check the
    /// opened descriptor against the directory entry, including its inode.
    fn open(&self, name: &str, directory: bool, modes: &[u32]) -> Result<Option<File>> {
        let leaf = component(name)?;
        let mut entry = std::mem::MaybeUninit::uninit();
        // SAFETY: the name is one component. fstatat fills entry on success.
        if unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                leaf.as_ptr(),
                entry.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(io_error(e))
            };
        }
        let st = unsafe { entry.assume_init() };
        let kind = if directory {
            libc::S_IFDIR
        } else {
            libc::S_IFREG
        };
        if st.st_mode & libc::S_IFMT != kind
            || st.st_uid != owner()
            || !modes.contains(&(u32::from(st.st_mode) & 0o7777))
            || (!directory && st.st_nlink != 1)
        {
            return Err(unsafe_root());
        }
        let flags = FLAGS | if directory { libc::O_DIRECTORY } else { 0 };
        // SAFETY: openat borrows a pinned parent and a terminated leaf.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), leaf.as_ptr(), flags) };
        if raw < 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        // SAFETY: successful openat returned a new owned descriptor.
        let file = unsafe { File::from_raw_fd(raw) };
        let m = file.metadata().map_err(io_error)?;
        if m.ino() != st.st_ino || m.dev() != st.st_dev as u64 {
            return Err(changed());
        }
        if m.uid() != owner()
            || m.mode() != u32::from(st.st_mode)
            || (!directory && m.nlink() != 1)
            || attributes(&file, name.as_bytes())? != self.device
        {
            return Err(unsafe_root());
        }
        Ok(Some(file))
    }

    pub(super) fn child(&self, name: &str) -> Result<Option<Self>> {
        self.subdir(name, &[0o700])
    }

    fn subdir(&self, name: &str, modes: &[u32]) -> Result<Option<Self>> {
        Ok(self.open(name, true, modes)?.map(|fd| Self {
            fd,
            device: self.device,
        }))
    }

    pub(super) fn dir(&self, name: &str) -> Result<Self> {
        self.child(name)?.ok_or_else(corrupt)
    }

    pub(super) fn file(&self, name: &str, mode: u32) -> Result<File> {
        self.open(name, false, &[mode])?.ok_or_else(corrupt)
    }

    pub(super) fn read(&self, name: &str, mode: u32, max: u64) -> Result<(File, Vec<u8>)> {
        let file = self.file(name, mode)?;
        let len = file.metadata().map_err(io_error)?.len();
        if len > max {
            return Err(limit());
        }
        let mut bytes = Vec::with_capacity(len as usize);
        (&file)
            .take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() as u64 != len {
            return Err(changed());
        }
        same(&file, &self.file(name, mode)?)?;
        Ok((file, bytes))
    }

    /// Reopen "." for an independent offset. Bound enumeration before
    /// allocating names, including in an unexpectedly large directory.
    pub(super) fn names(&self, max: usize) -> Result<BTreeSet<String>> {
        // SAFETY: "." is a literal. fdopendir owns the fd only on success.
        let raw = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c".".as_ptr(),
                FLAGS | libc::O_DIRECTORY,
            )
        };
        if raw < 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        let stream = unsafe { libc::fdopendir(raw) };
        if stream.is_null() {
            let err = io::Error::last_os_error();
            unsafe { libc::close(raw) };
            return Err(io_error(err));
        }
        let result = (|| {
            let mut names = BTreeSet::new();
            loop {
                // SAFETY: the stream is local and every name is copied before
                // the next readdir. Zero errno distinguishes EOF from error.
                unsafe { *libc::__error() = 0 };
                let entry = unsafe { libc::readdir(stream) };
                if entry.is_null() {
                    let err = io::Error::last_os_error();
                    return if err.raw_os_error() == Some(0) {
                        Ok(names)
                    } else {
                        Err(io_error(err))
                    };
                }
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                    .to_str()
                    .map_err(|_| unsafe_root())?;
                if name == "." || name == ".." {
                    continue;
                }
                if names.len() == max || !names.insert(name.to_owned()) {
                    return Err(corrupt());
                }
            }
        })();
        // SAFETY: fdopendir took ownership of raw. No references escape.
        unsafe { libc::closedir(stream) };
        result
    }
}

/// The four directory descriptors pin the whole spine. A partial image is
/// useful only for retiring an interrupted stage, never for serving a read.
pub(super) struct Image {
    dirs: Vec<Dir>,
    manifest: Vec<u8>,
    bundle: BTreeMap<String, Vec<u8>>,
}

impl Image {
    pub(super) fn open(root: Dir, partial: bool) -> Result<Self> {
        let mut names = root.names(2)?;
        if !names.remove("manifest.json") {
            if partial && names.is_empty() {
                return Ok(Self {
                    dirs: vec![root],
                    manifest: Vec::new(),
                    bundle: BTreeMap::new(),
                });
            }
            return Err(corrupt());
        }
        let (_, manifest) = root.read("manifest.json", 0o600, MAX_METADATA_BYTES)?;
        if manifest.is_empty() {
            return Err(corrupt());
        }
        let mut remaining = MAX_METADATA_BYTES - manifest.len() as u64;
        let mut dirs = vec![root];
        let mut bundle = BTreeMap::new();
        for (depth, level) in LEVELS.iter().enumerate() {
            if !names.remove(*level) {
                if !partial || !names.is_empty() {
                    return Err(corrupt());
                }
                break;
            }
            if !names.is_empty() {
                return Err(corrupt());
            }
            let modes: &[u32] = if partial { &[0o500, 0o700] } else { &[0o500] };
            let dir = dirs[depth].subdir(level, modes)?.ok_or_else(corrupt)?;
            let last = depth == LEVELS.len() - 1;
            names = dir.names(if last { MAX_ENTRIES + 1 } else { 2 })?;
            if names.remove("index.md") {
                let (_, bytes) = dir.read("index.md", 0o400, remaining)?;
                remaining -= bytes.len() as u64;
                bundle.insert(format!("{}index.md", PREFIXES[depth]), bytes);
            } else if !partial {
                return Err(corrupt());
            }
            if last {
                if names.len() > MAX_ENTRIES {
                    return Err(limit());
                }
                for name in &names {
                    digest(name.strip_suffix(".md").ok_or_else(corrupt)?)?;
                    let (_, bytes) = dir.read(name, 0o400, MAX_NOTE_BYTES)?;
                    bundle.insert(format!("{}{name}", PREFIXES[depth]), bytes);
                }
            }
            dirs.push(dir);
        }
        Ok(Self {
            dirs,
            manifest,
            bundle,
        })
    }

    pub(super) fn validate(&self, binding: &Binding, revision: &str) -> Result<Edition> {
        format::validate(binding, revision.as_bytes(), &self.manifest, &self.bundle)
    }

    pub(super) fn confirm(&self, parent: &Dir, name: &str) -> Result<()> {
        same(&self.dirs[0].fd, &parent.dir(name)?.fd)?;
        self.confirm_children(self.dirs.len() - 1, &[0o500])
    }

    // A descriptor can still refer to a directory moved out of the vault.
    // Require every remaining child to be linked to its pinned parent.
    fn confirm_children(&self, depth: usize, modes: &[u32]) -> Result<()> {
        for (pair, name) in self.dirs[..=depth].windows(2).zip(LEVELS) {
            let child = pair[0].subdir(name, modes)?.ok_or_else(changed)?;
            same(&pair[1].fd, &child.fd)?;
        }
        Ok(())
    }
}

// Slice 3 has no production writer. Keep mutations and fault injection out
// of the normal build until the daemon has a verified source of projections.
#[cfg(feature = "test-seams")]
pub(super) mod write {
    use std::fs::Permissions;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::memory::{
        format::{Entry, Order},
        retention,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Step {
        Space,
        Write,
        Sync,
        InstallEdition,
        InstallRepo,
        Switch,
        Retire,
        Unlink,
    }

    pub(crate) struct Writes<'a>(pub(crate) &'a mut dyn FnMut(Step) -> io::Result<()>);

    impl Writes<'_> {
        pub(crate) fn before(&mut self, step: Step) -> Result<()> {
            self.0(step).map_err(io_error)
        }

        pub(crate) fn sync(&mut self, file: &File) -> Result<()> {
            self.before(Step::Sync)?;
            strata_apfs::full_fsync(file).map_err(|_| error(Code::Unknown, "memory_io"))
        }

        pub(crate) fn space(&mut self, dir: &Dir, value: &Edition) -> Result<()> {
            self.before(Step::Space)?;
            let stat = volume(&dir.fd)?;
            // Allow a block of rounding per file, plus directory and pointer
            // overhead. A concurrent allocation can still make a write fail.
            let block = u64::from(stat.f_bsize);
            let overhead = (value.bundle().len() as u64 + 12) * block;
            if block == 0 || stat.f_bavail.saturating_mul(block) < value.bytes() + overhead {
                return Err(error(Code::Unknown, "memory_io"));
            }
            Ok(())
        }

        pub(crate) fn create(
            &mut self,
            parent: &Dir,
            name: &str,
            mode: u32,
            bytes: &[u8],
        ) -> Result<File> {
            let leaf = component(name)?;
            // SAFETY: the descriptor and leaf live through the call. O_EXCL
            // forbids opening existing data even if another writer races.
            let raw = unsafe {
                libc::openat(
                    parent.fd.as_raw_fd(),
                    leaf.as_ptr(),
                    FLAGS | libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
                    mode,
                )
            };
            if raw < 0 {
                return Err(io_error(io::Error::last_os_error()));
            }
            // SAFETY: openat created a new owned descriptor.
            let mut file = unsafe { File::from_raw_fd(raw) };
            same(&file, &parent.file(name, mode)?)?;
            if let Err(e) = self.0(Step::Write).and_then(|_| file.write_all(bytes)) {
                // Only this still-open, exclusively created inode is known
                // to be a short write. Never guess after losing its handle.
                self.before(Step::Unlink)?;
                same(&file, &parent.file(name, mode)?)?;
                parent.unlink(name, false)?;
                return Err(io_error(e));
            }
            self.sync(&file)?;
            Ok(file)
        }

        pub(crate) fn build(&mut self, stage: &Dir, value: &Edition) -> Result<()> {
            // The canonical manifest is the first file in and the last out.
            self.create(stage, "manifest.json", 0o600, value.manifest())?;
            self.sync(&stage.fd)?;
            let bundle = stage.mkdir("bundle", false)?;
            let wiki = bundle.mkdir("wiki", false)?;
            let sources = wiki.mkdir("sources", false)?;
            let dirs = [&bundle, &wiki, &sources];
            for (path, bytes) in value.bundle() {
                let (depth, leaf) = match path.rsplit_once('/') {
                    None => (0, path.as_str()),
                    Some(("wiki", name)) => (1, name),
                    Some(("wiki/sources", name)) => (2, name),
                    _ => return Err(corrupt()),
                };
                self.create(dirs[depth], leaf, 0o400, bytes)?;
            }
            for dir in dirs.into_iter().rev() {
                dir.fd
                    .set_permissions(Permissions::from_mode(0o500))
                    .map_err(io_error)?;
                self.sync(&dir.fd)?;
            }
            self.sync(&stage.fd)
        }
    }

    impl Dir {
        pub(crate) fn mkdir(&self, name: &str, allow_existing: bool) -> Result<Self> {
            let leaf = component(name)?;
            // SAFETY: the pinned directory and single component are live.
            if unsafe { libc::mkdirat(self.fd.as_raw_fd(), leaf.as_ptr(), 0o700) } != 0 {
                let e = io::Error::last_os_error();
                if !allow_existing || e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io_error(e));
                }
            }
            self.dir(name)
        }

        pub(crate) fn rename(&self, name: &str, into: &Dir, to: &str, flags: u32) -> Result<()> {
            let from = component(name)?;
            let dest = component(to)?;
            // SAFETY: both parent descriptors and both C strings stay live.
            let rc = unsafe {
                libc::renameatx_np(
                    self.fd.as_raw_fd(),
                    from.as_ptr(),
                    into.fd.as_raw_fd(),
                    dest.as_ptr(),
                    flags,
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Err(changed())
                } else {
                    Err(io_error(e))
                }
            }
        }

        pub(crate) fn unlink(&self, name: &str, dir: bool) -> Result<()> {
            let leaf = component(name)?;
            let flags = if dir { libc::AT_REMOVEDIR } else { 0 };
            // SAFETY: unlinkat sees only a verified parent and one component.
            if unsafe { libc::unlinkat(self.fd.as_raw_fd(), leaf.as_ptr(), flags) } != 0 {
                return Err(io_error(io::Error::last_os_error()));
            }
            Ok(())
        }
    }

    impl Image {
        /// A crash may leave only a subset of generated files. The manifest
        /// still has to validate in full, and every remaining byte must be
        /// accounted for before even the first chmod or unlink.
        pub(crate) fn check_stage(&self, binding: &Binding) -> Result<()> {
            if self.manifest.is_empty() {
                return Ok(()); // open accepted only an empty reserved slot.
            }
            #[derive(serde::Deserialize)]
            struct Window {
                entries: Vec<Entry>,
                evicted_through: Option<Order>,
            }
            let window: Window = serde_json::from_slice(&self.manifest).map_err(|_| corrupt())?;
            retention::check_order(&window.entries, window.evicted_through.as_ref())?;
            let expected = format::render(binding, window.entries, window.evicted_through)?;
            format::validate(
                binding,
                expected.revision().as_bytes(),
                &self.manifest,
                expected.bundle(),
            )?;
            if self
                .bundle
                .iter()
                .any(|(path, bytes)| expected.bundle().get(path) != Some(bytes))
            {
                return Err(corrupt());
            }
            Ok(())
        }

        pub(crate) fn erase(
            &self,
            parent: &Dir,
            stage: &str,
            writes: &mut Writes<'_>,
            guard: impl Fn() -> Result<()>,
        ) -> Result<()> {
            let check = |depth| {
                guard()?;
                same(&self.dirs[0].fd, &parent.dir(stage)?.fd)?;
                self.confirm_children(depth, &[0o500, 0o700])
            };
            check(self.dirs.len() - 1)?;
            // Unseal only the pinned directories, never a file or link.
            for dir in self.dirs.iter().skip(1) {
                dir.fd
                    .set_permissions(Permissions::from_mode(0o700))
                    .map_err(io_error)?;
            }
            let remove = |depth: usize, name: &str, mode, bytes: &[u8], writes: &mut Writes<'_>| {
                writes.before(Step::Unlink)?;
                check(depth)?;
                let dir = &self.dirs[depth];
                let (_, actual) = dir.read(name, mode, bytes.len() as u64)?;
                if actual != bytes {
                    return Err(changed());
                }
                dir.unlink(name, false)
            };
            for depth in (1..self.dirs.len()).rev() {
                let dir = &self.dirs[depth];
                for (path, bytes) in &self.bundle {
                    if let Some(leaf) = path.strip_prefix(PREFIXES[depth - 1])
                        && !leaf.contains('/')
                    {
                        remove(depth, leaf, 0o400, bytes, writes)?;
                    }
                }
                writes.sync(&dir.fd)?;
                let above = &self.dirs[depth - 1];
                let name = LEVELS[depth - 1];
                writes.before(Step::Unlink)?;
                check(depth)?;
                above.unlink(name, true)?;
            }
            let root = &self.dirs[0];
            writes.sync(&root.fd)?;
            if !self.manifest.is_empty() {
                remove(0, "manifest.json", 0o600, &self.manifest, writes)?;
                writes.sync(&root.fd)?;
            }
            writes.before(Step::Unlink)?;
            check(0)?;
            parent.unlink(stage, true)?;
            writes.sync(&parent.fd)
        }
    }
}
