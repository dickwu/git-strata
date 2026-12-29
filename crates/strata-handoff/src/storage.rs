//! All five documents use the same publication path. A manifest is never
//! overwritten from a caller's snapshot: take the lock, then read it afresh.

use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use strata_types::{Code, RunId, StrataError};

use crate::file::{check_limit, invalid};
use crate::{
    CandidateVersion, HandoffFile, Layout, Manifest, Result, ReviewRequest, ReviewVerdict,
    StepInput, StepVerdict,
};

const LOCK_WAIT: Duration = Duration::from_secs(5);
const FILE_MODE: u32 = 0o600;
static SEQ: AtomicU64 = AtomicU64::new(0);

/// A consistent copy of the five documents used to inspect a strict run.
/// The flow crate owns the two flow schemas. Neither the descriptors nor
/// the locks escape the read, and the private contents have no Debug impl.
pub struct FlowSnapshot<R> {
    pub run: R,
    pub manifest: Manifest,
    pub resolved: Vec<u8>,
    pub request: ReviewRequest,
    pub verdict: ReviewVerdict,
}

fn changed() -> StrataError {
    StrataError::new(Code::Drift, "handoff snapshot changed")
        .with_detail(json!({"reason": "handoff_changed"}))
}

/// Hold each inode until the last recheck, including both locks. A writer
/// can atomically replace a name without changing the old open file.
struct Source {
    path: PathBuf,
    file: File,
    meta: Metadata,
}

impl Source {
    fn root(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(invalid("handoff_run", "expected an absolute data root"));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY | libc::O_CLOEXEC)
            .open(path)
            .map_err(io_error)?;
        Self::pin(path, file)
    }

    fn pin(path: &Path, file: File) -> Result<Self> {
        let meta = file.metadata().map_err(io_error)?;
        // SAFETY: geteuid takes no arguments.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(invalid("handoff_run", "unsafe handoff source"));
        }
        let source = Self {
            path: path.to_owned(),
            file,
            meta,
        };
        source.check()?;
        Ok(source)
    }

    fn entry(&self, path: &Path) -> Result<(CString, libc::stat)> {
        let name = path.file_name().ok_or_else(changed)?;
        let name = CString::new(name.as_bytes()).map_err(|_| changed())?;
        let mut entry = std::mem::MaybeUninit::uninit();
        // SAFETY: the name is a single terminated component. fstatat
        // initializes the output on success. Reject devices before opening.
        if unsafe {
            libc::fstatat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                entry.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io_error(io::Error::last_os_error()));
        }
        Ok((name, unsafe { entry.assume_init() }))
    }

    fn dir(&self, path: &Path) -> Result<Self> {
        self.child(path, true)
    }

    fn file(&self, path: &Path) -> Result<Self> {
        self.child(path, false)
    }

    fn child(&self, path: &Path, directory: bool) -> Result<Self> {
        let (name, entry) = self.entry(path)?;
        let kind = if directory {
            libc::S_IFDIR
        } else {
            libc::S_IFREG
        };
        if entry.st_mode & libc::S_IFMT != kind
            || entry.st_dev as u64 != self.meta.dev()
            || (!directory && entry.st_nlink != 1)
        {
            return Err(invalid("handoff_run", "invalid handoff snapshot source"));
        }
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | libc::O_NOFOLLOW
            | if directory { libc::O_DIRECTORY } else { 0 };
        // SAFETY: openat borrows the pinned parent and the component above.
        let fd = unsafe { libc::openat(self.file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        // SAFETY: openat returned a new descriptor owned by this function.
        let source = Self::pin(path, unsafe { File::from_raw_fd(fd) })?;
        source.check_entry(&entry)?;
        Ok(source)
    }

    fn check_entry(&self, entry: &libc::stat) -> Result<()> {
        if self.meta.ino() != entry.st_ino || self.meta.dev() != entry.st_dev as u64 {
            return Err(changed());
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        // Check the actual spelling and attachment, even on case-insensitive
        // APFS. Directory timestamps can change for unrelated runs.
        let mut actual = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes into this buffer.
        if unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_GETPATH, actual.as_mut_ptr()) } != 0
            || actual.split(|b| *b == 0).next() != Some(self.path.as_os_str().as_bytes())
        {
            return Err(changed());
        }
        let now = self.file.metadata().map_err(io_error)?;
        if now.nlink() == 0
            || now.mode() != self.meta.mode()
            || now.uid() != self.meta.uid()
            || (now.is_file()
                && (now.nlink() != 1
                    || now.len() != self.meta.len()
                    || now.ctime() != self.meta.ctime()
                    || now.ctime_nsec() != self.meta.ctime_nsec()
                    || now.mtime() != self.meta.mtime()
                    || now.mtime_nsec() != self.meta.mtime_nsec()))
        {
            return Err(changed());
        }
        Ok(())
    }

    fn lock(&self, path: &Path) -> Result<Self> {
        let source = self.file(path)?;
        source.file.try_lock_shared().map_err(|e| match e {
            TryLockError::WouldBlock => StrataError::new(Code::Busy, "handoff snapshot is locked")
                .with_detail(json!({"reason": "handoff_locked"})),
            TryLockError::Error(e) => io_error(e),
        })?;
        Ok(source)
    }

    fn bytes(&self, limit: usize) -> Result<Vec<u8>> {
        let len = self.meta.len() as usize;
        check_limit("handoff_size", "file", len, limit)?;
        let mut bytes = vec![0; len];
        self.file.read_exact_at(&mut bytes, 0).map_err(io_error)?;
        self.check()?;
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(invalid("handoff_schema", "expected a handoff object"));
        }
        Ok(bytes)
    }

    fn document<T: HandoffFile>(&self) -> Result<T> {
        T::decode(&self.bytes(T::MAX_BYTES)?)
    }
}

/// Use the same error mapping for caller-managed handoff directories and files.
pub fn io_error(e: io::Error) -> StrataError {
    let code = match e.kind() {
        ErrorKind::NotFound => Code::NoSuchPath,
        ErrorKind::AlreadyExists => Code::Exists,
        ErrorKind::NotADirectory => Code::NotDirectory,
        ErrorKind::ReadOnlyFilesystem => Code::ReadOnly,
        _ if e.raw_os_error() == Some(libc::ELOOP) => Code::InvalidInput,
        _ => Code::Unknown,
    };
    StrataError::new(code, format!("handoff file operation failed: {e}"))
        .with_detail(json!({"reason": "handoff_io", "errno": e.raw_os_error()}))
}

impl Layout {
    /// Probe only run.json before taking any lock. The caller selects the
    /// final review slot from a terminal candidate, or declines the read.
    /// Take existing locks in prune order, without waiting or writing a PID.
    /// Keep `inspect` local to the supplied documents. I discard its result
    /// if a source changed and drop both locks before returning to the caller.
    pub fn with_flow_snapshot<R: HandoffFile, T>(
        &self,
        select: impl FnOnce(&R) -> Result<Option<(u8, String)>>,
        inspect: impl FnOnce(FlowSnapshot<R>) -> Result<T>,
    ) -> Result<Option<T>> {
        let parent = self.run_dir().parent().ok_or_else(changed)?;
        let root = Source::root(parent.parent().ok_or_else(changed)?)?;
        let handoff = root.dir(parent)?;
        let dir = handoff.dir(self.run_dir())?;
        let flow = dir.dir(&self.flow())?;
        let state = flow.file(&self.run_json())?;
        let limit = R::MAX_BYTES.min(Manifest::MAX_BYTES);
        let before = state.bytes(limit)?;
        let run = R::decode(&before)?;
        let Some((round, scope)) = select(&run)? else {
            return Ok(None);
        };
        let slot = self.review(round, &scope)?;
        let runner = flow.lock(&self.run_lock())?;
        let writer = dir.lock(&self.lock())?;
        if state.bytes(limit)? != before {
            return Err(changed());
        }

        let index = dir.file(&self.manifest())?;
        let manifest = index.document()?;
        self.check_manifest(&manifest)?;
        let definition = flow.file(&self.flow().join("resolved.json"))?;
        let resolved = definition.bytes(Manifest::MAX_BYTES)?;
        let reviews = dir.dir(&self.reviews())?;
        let review = reviews.dir(slot.dir())?;
        let request = review.file(&slot.request())?;
        let verdict = review.file(&slot.verdict())?;
        let result = inspect(FlowSnapshot {
            run,
            manifest,
            resolved,
            request: request.document()?,
            verdict: verdict.document()?,
        })?;
        for (source, parent) in [
            (&verdict, &review),
            (&request, &review),
            (&review, &reviews),
            (&reviews, &dir),
            (&definition, &flow),
            (&index, &dir),
            (&state, &flow),
            (&writer, &dir),
            (&runner, &flow),
            (&flow, &dir),
            (&dir, &handoff),
            (&handoff, &root),
        ] {
            let (_, entry) = parent.entry(&source.path)?;
            source.check_entry(&entry)?;
            source.check()?;
        }
        root.check()?;
        Ok(Some(result))
    }

    /// Initialize an already-created run once. Refuse to replace even an
    /// unreadable or malformed manifest.
    pub fn create_manifest(&self, manifest: &Manifest) -> Result<()> {
        let _lock = lock_manifest(&self.lock(), LOCK_WAIT)?;
        match fs::symlink_metadata(self.manifest()) {
            Ok(_) => {
                return Err(
                    StrataError::new(Code::Exists, "handoff manifest already exists")
                        .with_detail(json!({"reason": "handoff_exists"})),
                );
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(io_error(e)),
        }
        self.publish_manifest(manifest)
    }

    pub fn read_manifest(&self) -> Result<Manifest> {
        let manifest = Manifest::read(&self.manifest())?;
        self.check_manifest(&manifest)?;
        Ok(manifest)
    }

    /// Hold an exclusive flock from before the read through the directory
    /// sync. The caller supplies timestamps. An error from `update` aborts
    /// publication; don't reenter this method from the closure.
    pub fn update_manifest<T>(&self, update: impl FnOnce(&mut Manifest) -> Result<T>) -> Result<T> {
        let _lock = lock_manifest(&self.lock(), LOCK_WAIT)?;
        let mut manifest = self.read_manifest()?;
        let result = update(&mut manifest)?;
        self.publish_manifest(&manifest)?;
        Ok(result)
    }

    fn check_manifest(&self, manifest: &Manifest) -> Result<()> {
        if manifest.root != self.run_dir() {
            return Err(invalid(
                "handoff_schema",
                "manifest root does not match run directory",
            ));
        }
        self.check_run(&manifest.run_id)
    }

    fn publish_manifest(&self, manifest: &Manifest) -> Result<()> {
        self.check_manifest(manifest)?;
        publish(&self.manifest(), manifest)
    }

    fn check_run(&self, run_id: &RunId) -> Result<()> {
        if run_id != self.run_id() {
            return Err(invalid(
                "handoff_schema",
                "handoff file belongs to a different run",
            ));
        }
        Ok(())
    }

    pub fn write_step_input(&self, value: &StepInput) -> Result<()> {
        self.check_run(&value.run_id)?;
        publish(
            &self.step(value.step.index, &value.step.name)?.input(),
            value,
        )
    }

    pub fn write_step_verdict(&self, value: &StepVerdict) -> Result<()> {
        self.check_run(&value.run_id)?;
        publish(
            &self.step(value.step.index, &value.step.name)?.verdict(),
            value,
        )
    }

    pub fn write_review_request(&self, value: &ReviewRequest) -> Result<()> {
        self.check_run(&value.run_id)?;
        publish(&self.review(value.round, &value.scope)?.request(), value)
    }

    pub fn write_review_verdict(&self, value: &ReviewVerdict) -> Result<()> {
        self.check_run(&value.run_id)?;
        if self.requested_version(value.round, &value.scope)? != value.version {
            return Err(invalid(
                "verdict_schema",
                "verdict does not match the requested candidate",
            ));
        }
        publish(&self.review(value.round, &value.scope)?.verdict(), value)
    }

    /// Standalone v1 verdicts do not need a request. An existing request
    /// must be valid for this exact slot, even when the draft names it too.
    pub fn requested_version(&self, round: u8, scope: &str) -> Result<Option<CandidateVersion>> {
        let paths = self.review(round, scope)?;
        let request = match ReviewRequest::read(&paths.request()) {
            Err(e) if e.code == Code::NoSuchPath => return Ok(None),
            other => other?,
        };
        if request.run_id != *self.run_id() || request.round != round || request.scope != scope {
            return Err(invalid(
                "verdict_schema",
                "review request belongs to a different slot",
            ));
        }
        Ok(request.version)
    }
}

fn publish(path: &Path, value: &impl HandoffFile) -> Result<()> {
    let bytes = value.encode()?;
    write_atomic(path, |file| file.write_all(&bytes)).map_err(io_error)
}

// Like strata_client::safe_file, but with a fixed mode and mandatory directory
// sync. All destinations are built by Layout, never taken from document paths.
pub(crate) fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().expect("handoff files have a parent");
    let name = path
        .file_name()
        .unwrap()
        .to_str()
        .expect("fixed ASCII file name");
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    // create_new requests O_CREAT | O_EXCL. If it fails, the name isn't ours.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let result = (|| {
        file.set_permissions(Permissions::from_mode(FILE_MODE))?;
        write(&mut file)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    directory.sync_all()
}

// A dry-run probe must neither create the file nor change its mode.
pub(crate) fn open_lock(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .mode(FILE_MODE)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(invalid(
            "handoff_lock",
            "expected a regular, singly linked handoff lock",
        ));
    }
    // A restrictive umask can clear owner bits even on a fresh lock.
    if create && meta.mode() & 0o7777 != FILE_MODE {
        file.set_permissions(Permissions::from_mode(FILE_MODE))
            .map_err(io_error)?;
    }
    Ok(file)
}

// Each writer opens a separate file description. On macOS File::try_lock
// takes flock(LOCK_EX | LOCK_NB); closing this file releases it on every exit.
pub(crate) fn lock_manifest(path: &Path, timeout: Duration) -> Result<File> {
    let file = open_lock(path, true)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => (),
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => (),
            Err(TryLockError::Error(e)) => return Err(io_error(e)),
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
        if start.elapsed() >= timeout {
            return Err(StrataError::new(Code::Busy, "handoff manifest is locked")
                .with_detail(json!({"reason": "handoff_locked"})));
        }
    }
}
