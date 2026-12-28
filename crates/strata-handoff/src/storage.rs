//! All five documents use the same publication path. A manifest is never
//! overwritten from a caller's snapshot: take the lock, then read it afresh.

use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use strata_types::{Code, RunId, StrataError};

use crate::file::invalid;
use crate::{
    CandidateVersion, HandoffFile, Layout, Manifest, Result, ReviewRequest, ReviewVerdict,
    StepInput, StepVerdict,
};

const LOCK_WAIT: Duration = Duration::from_secs(5);
const FILE_MODE: u32 = 0o600;
static SEQ: AtomicU64 = AtomicU64::new(0);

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
