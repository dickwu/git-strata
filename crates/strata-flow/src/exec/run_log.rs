//! `steps/<NN>-<name>/run.log` (§3.2, §3.3): append-only, `0600`, at most
//! [`RUN_LOG_MAX_BYTES`] per step, then one truncation marker and no more.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use serde_json::json;
use strata_handoff::io_error;
use strata_handoff::layout::RUN_LOG_MAX_BYTES;
use strata_types::{Code, StrataError};

use crate::Result;

const FILE_MODE: u32 = 0o600;

/// The step's log, shared by both reader threads. Write failures never reach
/// the child: the first one stops appending and is kept for [`RunLog::error`].
pub struct RunLog {
    sink: Mutex<Sink>,
}

struct Sink {
    file: File,
    len: u64,
    cap: u64,
    line_start: bool,
    truncated: bool,
    error: Option<ErrorKind>,
}

impl std::fmt::Debug for RunLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sink = self.sink();
        f.debug_struct("RunLog")
            .field("len", &sink.len)
            .field("truncated", &sink.truncated)
            .field("error", &sink.error)
            .finish()
    }
}

impl RunLog {
    /// Open `path` for appending, creating it if it is missing, and make it
    /// `0600`. The caller creates the step directory. A symlink, a non-regular
    /// file or a file with another hard link is refused: models may write
    /// here too (§3.1), so an existing file is not trusted.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_capped(path, RUN_LOG_MAX_BYTES as u64)
    }

    pub(crate) fn open_capped(path: &Path, cap: u64) -> Result<Self> {
        let file = open_append(path).map_err(io_error)?;
        let meta = file.metadata().map_err(io_error)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(StrataError::new(
                Code::InvalidInput,
                "run.log must be a regular, singly linked file",
            )
            .with_detail(json!({"reason": "handoff_run_log"})));
        }
        // Covers a file a model created, and a umask that cleared owner bits.
        if meta.mode() & 0o7777 != FILE_MODE {
            file.set_permissions(Permissions::from_mode(FILE_MODE))
                .map_err(io_error)?;
        }
        let len = meta.len();
        let line_start = len == 0 || ends_with(&file, len, b"\n");
        // The marker replaces the write that would have crossed the cap, so a
        // log an earlier attempt filled can still be shorter than the cap.
        let truncated = len >= cap || ends_with(&file, len, marker(cap).as_bytes());
        Ok(Self {
            sink: Mutex::new(Sink {
                file,
                len,
                cap,
                line_start,
                truncated,
                error: None,
            }),
        })
    }

    /// Write one `--- strata-flow: <label> ---` line, on a line of its own.
    /// [`run`](super::run) writes these around every attempt (§3.2). Control
    /// characters in `label` become spaces. Keep commands and values out of it.
    pub fn separator(&self, label: &str) {
        self.sink().line(label);
    }

    /// Whether the cap was reached, by this handle or an earlier attempt.
    pub fn truncated(&self) -> bool {
        self.sink().truncated
    }

    /// The first write error, after which nothing more was appended.
    pub fn error(&self) -> Option<ErrorKind> {
        self.sink().error
    }

    pub(crate) fn append(&self, bytes: &[u8]) {
        self.sink().write(bytes);
    }

    // A reader that panicked mid-write leaves a consistent Sink behind.
    fn sink(&self) -> MutexGuard<'_, Sink> {
        self.sink.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Sink {
    fn line(&mut self, text: &str) {
        let text: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let line = format!("{}--- strata-flow: {text} ---\n", self.newline());
        self.write(line.as_bytes());
    }

    fn newline(&self) -> &'static str {
        if self.line_start { "" } else { "\n" }
    }

    fn write(&mut self, bytes: &[u8]) {
        if self.truncated || self.error.is_some() || bytes.is_empty() {
            return;
        }
        if self.len.saturating_add(bytes.len() as u64) > self.cap {
            self.truncated = true;
            let marker = format!("{}{}", self.newline(), marker(self.cap));
            self.raw(marker.as_bytes());
            return;
        }
        self.raw(bytes);
    }

    fn raw(&mut self, bytes: &[u8]) {
        match self.file.write_all(bytes) {
            Ok(()) => {
                self.len += bytes.len() as u64;
                self.line_start = bytes.ends_with(b"\n");
            }
            Err(e) => self.error = Some(e.kind()),
        }
    }
}

fn marker(cap: u64) -> String {
    format!("--- strata-flow: run.log reached {cap} bytes; later output is not logged ---\n")
}

fn ends_with(file: &File, len: u64, suffix: &[u8]) -> bool {
    let Some(start) = len.checked_sub(suffix.len() as u64) else {
        return false;
    };
    let mut buf = vec![0; suffix.len()];
    file.read_exact_at(&mut buf, start).is_ok() && buf == suffix
}

// O_NONBLOCK keeps a FIFO planted at the path from blocking the open.
fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}
