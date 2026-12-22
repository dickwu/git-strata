//! One attempt of one resolved command (§4.6), after the subprocess pattern
//! of `strata-deps`' `build.rs`.
//!
//! [`run`] starts the command with stdin on `/dev/null`, no terminal, in a
//! process group of its own, with stdout and stderr on separate pipes. Two
//! reader threads append every chunk to the step's [`RunLog`], fill the
//! capture buffers that `capture_mode` selects, and keep the last
//! [`STDOUT_TAIL_BYTES`] of stdout for envelope recognition (§4.11). The
//! calling thread polls every [`POLL_INTERVAL`] for exit, the deadline and the
//! interrupt flag. Time is measured with [`Instant`], so time the machine
//! spends asleep does not count.
//!
//! - **Timeout.** SIGTERM to the group, up to [`TERM_GRACE`] for it to
//!   disappear, then SIGKILL and up to [`KILL_WAIT`]. The attempt fails with
//!   reason `timeout`.
//! - **Interrupt.** SIGTERM to the group and up to [`TERM_GRACE`]; no SIGKILL.
//!   A group that is still there is reported in [`Outcome::group_left`].
//! - **Cancel** (an [`Interrupt`] of a run that `flow cancel` ends). SIGTERM and
//!   [`TERM_GRACE`] as well, then SIGKILL, and a wait without a limit: the run
//!   gives up its locks next, so nothing of it may be left.
//! - **Exit.** The group is never signalled. If members remain, one `note:`
//!   line goes to stderr and [`Outcome::group_left`] is set.
//! - **Pipes.** Once the runner stops watching the group (exit seen, or
//!   termination finished), the readers get [`READER_GRACE`] to reach EOF.
//!   Then they take what is in the pipes at that moment, because a slow disk
//!   can have held them up, and stop waiting, so a process still holding a pipe
//!   cannot hang the runner. Each pipe that is still open then sets
//!   [`Outcome::pipes_open`] and goes to a detached thread that discards the
//!   rest of its output, so the writer neither blocks nor gets SIGPIPE.
//!
//! **Limitation.** A descendant that moves itself into another process group
//! or session (`setpgid`, `setsid`, `set -m` in a shell) is out of reach of
//! `killpg`: it survives a timeout or an interrupt. macOS offers nothing
//! stronger. Only the reader grace above bounds how long it can delay the
//! runner.
//!
//! [`run`] writes one separator line to `run.log` before each attempt and
//! one after it, saying how it ended. The caller writes `input.json` and the
//! cursor before calling [`run`], persists the pgid passed to `on_spawn`,
//! recognizes envelopes in [`Outcome::stdout_tail`] and applies the error
//! policy. This module decides none of that.

mod run_log;

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::panic;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub use run_log::RunLog;

use crate::{CaptureAfter, CaptureMode, Result, clean_text, render_shell};

/// How often the calling thread checks for exit, the deadline and the
/// interrupt flag.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// SIGTERM to SIGKILL on timeout, and the whole wait on interrupt. Same value
/// as `build.rs`' `TERM_GRACE`.
pub const TERM_GRACE: Duration = Duration::from_secs(10);
/// How long to wait for the group after SIGKILL.
pub const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long the readers may still wait for EOF once the group is done with.
pub const READER_GRACE: Duration = Duration::from_secs(2);
/// Per `capture_after` entry.
pub const CAPTURE_AFTER_TIMEOUT: Duration = Duration::from_secs(60);
/// For a step's `on_error` command.
pub const ON_ERROR_TIMEOUT: Duration = Duration::from_secs(60);
/// A cleaned, trimmed capture longer than this fails with `capture_too_large`.
pub const CAPTURE_MAX_BYTES: usize = 64 * 1024;
/// How much of the end of stdout [`Outcome::stdout_tail`] keeps.
pub const STDOUT_TAIL_BYTES: usize = 64 * 1024;

/// Raw bytes buffered per captured stream. More raw output than this is
/// `capture_too_large` without being cleaned: only escape sequences, control
/// characters and surrounding whitespace could shrink it back under the limit.
const CAPTURE_RAW_MAX: usize = 64 * CAPTURE_MAX_BYTES;
const GROUP_POLL: Duration = Duration::from_millis(20);
/// After a normal exit: lets background members that are just exiting (or
/// zombies awaiting their new parent) leave before the group counts as left.
const LEFTOVER_SETTLE: Duration = Duration::from_millis(200);
/// The most a pipe holds on macOS, so one read empties it.
const READ_CHUNK: usize = 64 * 1024;
const SHELL: &str = "/bin/sh";

#[derive(Clone, PartialEq, Eq)]
pub enum Program {
    /// `/bin/sh -c <script>`, already rendered with [`render_shell`].
    Shell(String),
    /// Argv mode. A `program` without a slash is looked up on the child's
    /// `PATH`, so a `PATH` in [`Spec::env`] applies. `args` are rendered with
    /// [`render_raw`](crate::render_raw).
    Argv { program: PathBuf, args: Vec<String> },
}

/// A resolved command. No `Debug`: scripts and environment values may hold
/// secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct Spec {
    pub program: Program,
    pub cwd: PathBuf,
    /// Set on top of the environment the runner inherited.
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    /// `None` captures nothing. `Both` is stdout, then stderr, each complete,
    /// with a newline between them if stdout has no trailing one.
    pub capture: Option<CaptureMode>,
}

impl Spec {
    /// One `capture_after` entry: `sh -c`, stdout captured, 60 seconds.
    pub fn for_capture_after(script: String, cwd: PathBuf, env: BTreeMap<String, String>) -> Self {
        Self {
            program: Program::Shell(script),
            cwd,
            env,
            timeout: CAPTURE_AFTER_TIMEOUT,
            capture: Some(CaptureMode::Stdout),
        }
    }

    /// A step's `on_error`: `sh -c`, nothing captured, 60 seconds (§4.3).
    pub fn for_on_error(script: String, cwd: PathBuf, env: BTreeMap<String, String>) -> Self {
        Self {
            program: Program::Shell(script),
            cwd,
            env,
            timeout: ON_ERROR_TIMEOUT,
            capture: None,
        }
    }

    /// A step's `verify` probe: `sh -c`, nothing captured. The design gives
    /// it no limit of its own, so the caller chooses `timeout`.
    pub fn for_verify(
        script: String,
        cwd: PathBuf,
        env: BTreeMap<String, String>,
        timeout: Duration,
    ) -> Self {
        Self {
            program: Program::Shell(script),
            cwd,
            env,
            timeout,
            capture: None,
        }
    }
}

/// How the direct child ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Self {
        match status.code() {
            Some(code) => Self::Code(code),
            None => Self::Signal(status.signal().unwrap_or(0)),
        }
    }
}

/// Why an attempt failed. Each variant has one snake_case [`reason`](Self::reason).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nothing started: a missing program or working directory, for example.
    Spawn {
        errno: Option<i32>,
    },
    Timeout,
    Interrupted,
    /// A non-zero exit code, or a signal the runner did not send.
    Exit(Exit),
    /// `try_wait` failed; the group was then terminated as on timeout.
    Wait {
        errno: Option<i32>,
    },
    CaptureTooLarge,
}

impl Failure {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Spawn { .. } => "spawn_failed",
            Self::Timeout => "timeout",
            Self::Interrupted => "interrupted",
            Self::Exit(_) => "exit_status",
            Self::Wait { .. } => "wait_failed",
            Self::CaptureTooLarge => "capture_too_large",
        }
    }
}

/// What ends a command early: the caller's flag. For a command of a run, also
/// whether `flow cancel` asked for it, which leaves a marker file.
#[derive(Clone, Debug)]
pub struct Interrupt<'a> {
    flag: &'a AtomicBool,
    cancel_marker: Option<PathBuf>,
}

impl<'a> From<&'a AtomicBool> for Interrupt<'a> {
    fn from(flag: &'a AtomicBool) -> Self {
        Self {
            flag,
            cancel_marker: None,
        }
    }
}

impl<'a> Interrupt<'a> {
    pub fn of_run(flag: &'a AtomicBool, cancel_marker: PathBuf) -> Self {
        Self {
            flag,
            cancel_marker: Some(cancel_marker),
        }
    }

    fn raised(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    fn canceled(&self) -> bool {
        self.cancel_marker.as_deref().is_some_and(Path::is_file)
    }
}

/// The result of one attempt.
#[derive(Clone, PartialEq, Eq)]
pub struct Outcome {
    /// `None` when the attempt succeeded: exit code 0 and, if requested, a
    /// capture within [`CAPTURE_MAX_BYTES`].
    pub failure: Option<Failure>,
    /// The process group, which is the child's pid. `None` if nothing started.
    pub pgid: Option<i32>,
    /// `None` if the child was never reaped (still running after an interrupt,
    /// or not started).
    pub exit: Option<Exit>,
    /// The cleaned, trimmed value, only when requested and successful.
    pub capture: Option<String>,
    /// The last bytes of raw stdout, at most [`STDOUT_TAIL_BYTES`].
    pub stdout_tail: Vec<u8>,
    /// Some process of the group was still there when the runner stopped
    /// watching it.
    pub group_left: bool,
    /// A process still held stdout or stderr open when the runner stopped
    /// waiting. Its later output is discarded: neither logged nor captured.
    pub pipes_open: bool,
    /// From spawn to the end of the readers.
    pub elapsed: Duration,
}

// Captures and output may hold secrets; show only their sizes.
impl std::fmt::Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outcome")
            .field("failure", &self.failure)
            .field("pgid", &self.pgid)
            .field("exit", &self.exit)
            .field("capture_len", &self.capture.as_ref().map(String::len))
            .field("stdout_tail_len", &self.stdout_tail.len())
            .field("group_left", &self.group_left)
            .field("pipes_open", &self.pipes_open)
            .field("elapsed", &self.elapsed)
            .finish()
    }
}

impl Outcome {
    fn not_started(failure: Failure) -> Self {
        Self {
            failure: Some(failure),
            pgid: None,
            exit: None,
            capture: None,
            stdout_tail: Vec::new(),
            group_left: false,
            pipes_open: false,
            elapsed: Duration::ZERO,
        }
    }

    pub fn succeeded(&self) -> bool {
        self.failure.is_none()
    }
}

/// Production values are the `pub const`s above; tests shorten them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) poll: Duration,
    pub(crate) term_grace: Duration,
    pub(crate) kill_wait: Duration,
    pub(crate) reader_grace: Duration,
}

impl Limits {
    pub(crate) const DESIGN: Self = Self {
        poll: POLL_INTERVAL,
        term_grace: TERM_GRACE,
        kill_wait: KILL_WAIT,
        reader_grace: READER_GRACE,
    };
}

/// Run one attempt and wait for it. `label` names the attempt in `run.log`,
/// such as `implement attempt 2`; keep commands and values out of it.
/// `on_spawn` receives the pgid right after the start, before any waiting. If
/// `interrupt` is already set, nothing starts. Setting it later terminates
/// the group as described in the module documentation.
pub fn run<'a>(
    spec: &Spec,
    label: &str,
    log: &RunLog,
    interrupt: impl Into<Interrupt<'a>>,
    on_spawn: impl FnOnce(i32),
) -> Outcome {
    run_with(spec, label, log, interrupt, on_spawn, &Limits::DESIGN)
}

pub(crate) fn run_with<'a>(
    spec: &Spec,
    label: &str,
    log: &RunLog,
    interrupt: impl Into<Interrupt<'a>>,
    on_spawn: impl FnOnce(i32),
    limits: &Limits,
) -> Outcome {
    let interrupt = interrupt.into();
    log.separator(label);
    if interrupt.raised() {
        log.separator(&format!("{label}: interrupted before start"));
        return Outcome::not_started(Failure::Interrupted);
    }
    let mut cmd = command(spec);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            log.separator(&format!("{label}: could not start: {e}"));
            return Outcome::not_started(Failure::Spawn {
                errno: e.raw_os_error(),
            });
        }
    };
    drop(cmd);
    let started = Instant::now();
    let pgid = child.id() as i32;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    on_spawn(pgid);

    let (capture_out, capture_err) = match spec.capture {
        None => (false, false),
        Some(CaptureMode::Stdout) => (true, false),
        Some(CaptureMode::Stderr) => (false, true),
        Some(CaptureMode::Both) => (true, true),
    };
    let stop = AtomicBool::new(false);
    let (ended, group_left, out, err) = thread::scope(|s| {
        let stop = &stop;
        let out = s.spawn(move || read_pipe(stdout, log, capture_out, true, stop, limits.poll));
        let err = s.spawn(move || read_pipe(stderr, log, capture_err, false, stop, limits.poll));
        let deadline = started.checked_add(spec.timeout);
        let (ended, group_left) = watch(&mut child, pgid, deadline, &interrupt, limits);
        let grace = Instant::now();
        while !(out.is_finished() && err.is_finished()) {
            if grace.elapsed() >= limits.reader_grace {
                stop.store(true, Ordering::SeqCst);
                break;
            }
            thread::sleep(GROUP_POLL);
        }
        // Stopped readers do not wait for output any more.
        let out = out.join().unwrap_or_else(|p| panic::resume_unwind(p));
        let err = err.join().unwrap_or_else(|p| panic::resume_unwind(p));
        (ended, group_left, out, err)
    });

    let exit = child.try_wait().ok().flatten().map(Exit::from);
    let mut failure = match ended {
        Ended::TimedOut => Some(Failure::Timeout),
        Ended::Interrupted => Some(Failure::Interrupted),
        Ended::WaitFailed(errno) => Some(Failure::Wait { errno }),
        Ended::Exited => match exit {
            Some(Exit::Code(0)) => None,
            Some(exit) => Some(Failure::Exit(exit)),
            // try_wait reported the exit, and Child keeps the status.
            None => Some(Failure::Wait { errno: None }),
        },
    };
    let pipes_open = out.abandoned || err.abandoned;
    let stdout_tail = tail_of(&out.tail).to_vec();
    let mut capture = None;
    if failure.is_none()
        && let Some(mode) = spec.capture
    {
        match captured(mode, out, err) {
            Some(value) => capture = Some(value),
            None => failure = Some(Failure::CaptureTooLarge),
        }
    }
    let outcome = Outcome {
        failure,
        pgid: Some(pgid),
        exit,
        capture,
        stdout_tail,
        group_left,
        pipes_open,
        elapsed: started.elapsed(),
    };
    log.separator(&format!("{label}: {}", ending(&outcome, spec.timeout)));
    outcome
}

fn ending(outcome: &Outcome, timeout: Duration) -> String {
    let mut text = match (&outcome.failure, outcome.exit) {
        (Some(Failure::Timeout), _) => format!("timed out after {timeout:?}"),
        (Some(Failure::Interrupted), _) => "interrupted".to_owned(),
        (Some(Failure::Wait { .. }), _) => {
            "lost track of the process; its group was terminated".to_owned()
        }
        (Some(Failure::CaptureTooLarge), _) => {
            format!("exit 0, but the capture exceeds {CAPTURE_MAX_BYTES} bytes")
        }
        (_, Some(Exit::Code(code))) => format!("exit {code}"),
        (_, Some(Exit::Signal(signal))) => format!("killed by signal {signal}"),
        (_, None) => "ended".to_owned(),
    };
    if outcome.group_left {
        text.push_str("; processes remain in its group");
    }
    if outcome.pipes_open {
        text.push_str("; a process still holds its output open, later output is not logged");
    }
    text
}

/// What [`capture_after`] produced.
#[derive(Debug)]
pub enum After {
    /// Every entry succeeded. Values in entry order.
    Captured(Vec<(String, String)>),
    /// Entry `name` failed and later entries did not run. Values captured by
    /// earlier entries are not returned.
    Failed { name: String, outcome: Outcome },
}

/// Run a step's `capture_after` entries in order, after its main command
/// succeeded (§4.3, §4.6). Each `run` is rendered with [`render_shell`] against
/// `vars` (which must already hold the step's own `capture`) plus the values
/// of the entries before it, then run per [`Spec::for_capture_after`] in the
/// step's `cwd` and `env`, labelled `capture_after <name>` in `log`. A
/// rendering error is returned as is; static validation should have made it
/// impossible.
pub fn capture_after<'a>(
    entries: &[CaptureAfter],
    vars: &BTreeMap<String, String>,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    log: &RunLog,
    interrupt: impl Into<Interrupt<'a>>,
    mut on_spawn: impl FnMut(i32),
) -> Result<After> {
    let interrupt = interrupt.into();
    let mut scope = vars.clone();
    let mut captured = Vec::with_capacity(entries.len());
    for entry in entries {
        let script = render_shell(&entry.run, &scope)?;
        let spec = Spec::for_capture_after(script, cwd.to_path_buf(), env.clone());
        let label = format!("capture_after {}", entry.name);
        let outcome = run(&spec, &label, log, interrupt.clone(), &mut on_spawn);
        match (&outcome.failure, &outcome.capture) {
            (None, Some(value)) => {
                scope.insert(entry.name.clone(), value.clone());
                captured.push((entry.name.clone(), value.clone()));
            }
            _ => {
                return Ok(After::Failed {
                    name: entry.name.clone(),
                    outcome,
                });
            }
        }
    }
    Ok(After::Captured(captured))
}

fn command(spec: &Spec) -> Command {
    let mut cmd = match &spec.program {
        Program::Shell(script) => {
            let mut cmd = Command::new(SHELL);
            cmd.arg("-c").arg(script);
            cmd
        }
        Program::Argv { program, args } => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            cmd
        }
    };
    cmd.current_dir(&spec.cwd)
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    cmd
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Exited,
    TimedOut,
    Interrupted,
    WaitFailed(Option<i32>),
}

/// Wait for the child, then deal with its group. Returns whether members
/// remained when the runner stopped watching.
fn watch(
    child: &mut Child,
    pgid: i32,
    deadline: Option<Instant>,
    interrupt: &Interrupt<'_>,
    limits: &Limits,
) -> (Ended, bool) {
    let ended = loop {
        match child.try_wait() {
            Ok(Some(_)) => break Ended::Exited,
            Ok(None) => {}
            Err(e) => break Ended::WaitFailed(e.raw_os_error()),
        }
        if interrupt.raised() {
            break Ended::Interrupted;
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            break Ended::TimedOut;
        }
        thread::sleep(left.map_or(limits.poll, |left| left.min(limits.poll)));
    };
    let gone = match ended {
        Ended::Exited => {
            let gone = wait_group(child, pgid, LEFTOVER_SETTLE);
            if !gone {
                eprintln!(
                    "note: process group {pgid} still has processes after its command exited; \
                     they were left running"
                );
            }
            gone
        }
        // The cancel can arrive during the grace period of an interrupt.
        Ended::Interrupted => {
            signal_group(child, pgid, libc::SIGTERM, limits.term_grace)
                || (interrupt.canceled() && signal_group(child, pgid, libc::SIGKILL, Duration::MAX))
        }
        Ended::TimedOut | Ended::WaitFailed(_) => {
            signal_group(child, pgid, libc::SIGTERM, limits.term_grace)
                || signal_group(child, pgid, libc::SIGKILL, limits.kill_wait)
        }
    };
    (ended, !gone)
}

/// Signal the group, which had members a moment ago. Returns whether it is
/// gone within `limit`.
fn signal_group(child: &mut Child, pgid: i32, signal: libc::c_int, limit: Duration) -> bool {
    // SAFETY: signalling the child's own process group. Only this thread
    // reaps the leader, and a pgid is not reused while its group has members.
    unsafe { libc::killpg(pgid, signal) };
    wait_group(child, pgid, limit)
}

fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let rc = unsafe { libc::killpg(pgid, 0) };
    rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Wait until the group is empty (reaping the leader) or `limit` passes.
fn wait_group(child: &mut Child, pgid: i32, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        let _ = child.try_wait();
        if group_gone(pgid) {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(GROUP_POLL);
    }
}

#[derive(Default)]
pub(crate) struct Collected {
    pub(crate) capture: Vec<u8>,
    capture_overflow: bool,
    tail: Vec<u8>,
    pub(crate) abandoned: bool,
}

impl Collected {
    fn take(&mut self, chunk: &[u8], log: &RunLog, capture: bool, tail: bool) {
        log.append(chunk);
        if capture && !self.capture_overflow {
            if self.capture.len() + chunk.len() > CAPTURE_RAW_MAX {
                self.capture_overflow = true;
                self.capture = Vec::new();
            } else {
                self.capture.extend_from_slice(chunk);
            }
        }
        if tail {
            self.tail.extend_from_slice(chunk);
            if self.tail.len() > 2 * STDOUT_TAIL_BYTES {
                let cut = self.tail.len() - STDOUT_TAIL_BYTES;
                self.tail.drain(..cut);
            }
        }
    }
}

/// Poll first, so the thread can notice `stop` even while a process outside
/// the runner's reach keeps the pipe open without writing. A slow disk can hold
/// this thread up in [`RunLog`] for longer than the grace, so `stop` does not
/// mean that all the command wrote has been read.
pub(crate) fn read_pipe<P: Read + AsRawFd + Send + 'static>(
    mut pipe: P,
    log: &RunLog,
    capture: bool,
    tail: bool,
    stop: &AtomicBool,
    poll: Duration,
) -> Collected {
    let fd = pipe.as_raw_fd();
    let timeout = i32::try_from(poll.as_millis()).unwrap_or(i32::MAX);
    let mut got = Collected::default();
    let mut buf = vec![0; READ_CHUNK];
    let mut late_reads = 0;
    loop {
        let stopped = stop.load(Ordering::SeqCst);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for a descriptor this thread owns.
        let rc = unsafe { libc::poll(&mut pfd, 1, if stopped { 0 } else { timeout }) };
        // After the stop, the first read takes what is there and the second
        // finds the end, unless a process goes on writing.
        if stopped && (rc == 0 || late_reads == 2) {
            got.abandoned = true;
            // If the thread cannot start, dropping the closure closes the pipe.
            let _ = thread::Builder::new()
                .name("strata-flow-drain".to_owned())
                .spawn(move || drain(pipe));
            break;
        }
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        // Readable or hung up: read does not block.
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                got.take(&buf[..n], log, capture, tail);
                late_reads += u8::from(stopped);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => break,
        }
    }
    got
}

fn drain(mut pipe: impl Read) {
    let mut buf = [0; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn tail_of(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.len().saturating_sub(STDOUT_TAIL_BYTES)..]
}

/// `None` means `capture_too_large`.
fn captured(mode: CaptureMode, out: Collected, err: Collected) -> Option<String> {
    let bytes = match mode {
        CaptureMode::Stdout if !out.capture_overflow => out.capture,
        CaptureMode::Stderr if !err.capture_overflow => err.capture,
        CaptureMode::Both if !out.capture_overflow && !err.capture_overflow => {
            let mut bytes = out.capture;
            if !bytes.is_empty() && !err.capture.is_empty() && !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            bytes.extend_from_slice(&err.capture);
            bytes
        }
        _ => return None,
    };
    let value = clean_text(&String::from_utf8_lossy(&bytes))
        .trim()
        .to_owned();
    (value.len() <= CAPTURE_MAX_BYTES).then_some(value)
}
