//! The app supervisor: while the app runs, start the daemon whenever it is
//! down, except after an explicit `git-strata daemon stop`. A changed build
//! is re-registered (bootstrapped from the current plist), never kickstarted.
//! launchd keeps login, crashes and same-build respawns. It never stops
//! anything.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::Code;

use crate::error::GuiError;
use crate::service::launchctl::{printed_failed_exit, printed_path, printed_pid, printed_program};
use crate::service::{
    AGENT_LABEL, AgentState, ServiceManager, agent_state, disable_and_bootout_seen_loaded,
    journaled_bootstrap, plist_for_home,
};
use crate::update::reregister_journal;
use crate::update::txn::TxnStore;

const STAMP_NAME: &str = "daemon-registration.json";
const UNLOAD_WAIT: Duration = Duration::from_secs(15);

/// Codex l2r1 #6: the stamp's format. v0.3.6 wrote `{version, cdhash}`
/// (format 0), also after a version-only reply: such a stamp proves
/// nothing and is never read as evidence. The file name stays the same, so
/// an older app's registration changes still remove ours.
pub const STAMP_FORMAT: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationStamp {
    #[serde(default)]
    pub format: u32,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdhash: Option<String>,
}

impl RegistrationStamp {
    pub fn from_bundle(version: impl Into<String>, cdhash: Option<String>) -> Self {
        Self {
            format: STAMP_FORMAT,
            version: version.into(),
            cdhash: cdhash.map(|value| value.to_ascii_lowercase()),
        }
    }

    /// The same build, proven by a CDHash on both sides. Two missing hashes
    /// prove nothing (a rebuild keeps the version), so they never match and
    /// the job is re-registered rather than kickstarted.
    pub fn matches(&self, bundle: &Self) -> bool {
        self.version == bundle.version && self.cdhash.is_some() && self.cdhash == bundle.cdhash
    }
}

pub fn stamp_path(home: &Path) -> PathBuf {
    crate::update::cache::path(home).with_file_name(STAMP_NAME)
}

/// Stamp paths this process could neither unlink nor empty (Codex l2r1
/// #6): never read as evidence until a later write or removal succeeds.
static UNTRUSTED: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn untrusted() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<PathBuf>> {
    UNTRUSTED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The stamp's permission bits, set by [`write_stamp`]. [`read_stamp`]
/// accepts no other: a revoked (`chmod 0`) stamp, or one whose mode anyone
/// changed, is never evidence.
const STAMP_MODE: u32 = 0o600;

/// Codex l2r1 #6 / l2r2 #1: invalidation never fails open and never
/// changes another file. Unlink; else replace the path with an empty file
/// (temp + rename, which never follows a symlink); else empty it in place,
/// only through a no-follow descriptor of a singly linked regular file we
/// own. Each of these reads as no stamp. If all three are refused, this
/// process stops trusting the path, clears the file's permission bits
/// (same checks; a chmod needs no directory or file write access) and
/// replaces a marker outside its directory with the file's identity, so a
/// relaunched app does not trust it either. A stamp none of this could
/// reach (not ours, linked, a read-only file system) is never read anyway
/// ([`read_stamp`] trusts only a file it could revoke).
fn invalidate(path: &Path) {
    use strata_client::safe_file;
    let gone = match fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => {
            safe_file::write_atomic(path, b"", STAMP_MODE, false).is_ok()
                || safe_file::truncate_sole(path).is_ok()
        }
    };
    if gone {
        untrusted().remove(path);
        return;
    }
    untrusted().insert(path.to_path_buf());
    let _ = safe_file::revoke_mode(path);
    if let (Some(marker), Some(identity)) = (untrusted_marker(path), file_identity(path)) {
        let _ = safe_file::write_atomic(&marker, identity.as_bytes(), 0o600, false);
    }
}

/// The persisted distrust of an un-invalidatable stamp: one level up, since
/// the stamp's own directory is the one that refused the unlink (e.g.
/// `Application Support/io.github.dickwu.git-strata.daemon-registration.json.untrusted`).
fn untrusted_marker(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let mut name = parent.file_name()?.to_os_string();
    name.push(".");
    name.push(path.file_name()?);
    name.push(".untrusted");
    Some(parent.with_file_name(name))
}

/// Device, inode, size and mtime: a successful write (temp file + rename)
/// is a new file, so the marker never matches it.
fn file_identity(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    Some(format!(
        "{} {} {} {}.{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

fn marked_untrusted(path: &Path) -> bool {
    untrusted_marker(path)
        .and_then(|marker| fs::read_to_string(marker).ok())
        .is_some_and(|marked| Some(marked) == file_identity(path))
}

pub fn read_stamp(home: &Path) -> Option<RegistrationStamp> {
    let path = stamp_path(home);
    if untrusted().contains(&path) || marked_untrusted(&path) {
        return None;
    }
    let text = strata_client::safe_file::read_revocable(&path, STAMP_MODE).ok()?;
    serde_json::from_str(&text)
        .ok()
        .filter(|stamp: &RegistrationStamp| stamp.format == STAMP_FORMAT)
}

/// Atomic: a torn stamp would read as "missing" and is harmless, but a
/// partial write must never read as another build.
pub fn write_stamp(home: &Path, stamp: &RegistrationStamp) -> Result<(), GuiError> {
    write_stamp_at(&stamp_path(home), stamp)
}

/// Codex l3r1 #4: the stamp a restored shipped app reads after a verified
/// rollback handoff. A v0.3.6 app with no transaction leaves a down daemon
/// stopped only when the stamp's `{version, cdhash}` equals its bundle's
/// (v0.3.6 registration.rs:36-38, 70-83). Written as format 0, which this
/// version's [`read_stamp`] never reads as evidence.
pub fn write_handoff_stamp(
    update_json: &Path,
    version: &str,
    cdhash: Option<String>,
) -> Result<(), GuiError> {
    #[cfg(test)]
    if let Some(home) = std::env::var_os("HOME") {
        // A test must never reach the live install's stamp.
        assert!(!update_json.starts_with(Path::new(&home).join("Library")));
    }
    let stamp = RegistrationStamp {
        format: 0,
        ..RegistrationStamp::from_bundle(version, cdhash)
    };
    write_stamp_at(&update_json.with_file_name(STAMP_NAME), &stamp)
}

fn write_stamp_at(path: &Path, stamp: &RegistrationStamp) -> Result<(), GuiError> {
    let path = path.to_path_buf();
    let parent = path
        .parent()
        .ok_or_else(|| io_error("the stamp path has no parent"))?;
    fs::create_dir_all(parent).map_err(io_error)?;
    let body = serde_json::to_vec_pretty(stamp).map_err(io_error)?;
    strata_client::safe_file::write_atomic(&path, &body, STAMP_MODE, false).map_err(io_error)?;
    untrusted().remove(&path);
    if let Some(marker) = untrusted_marker(&path) {
        // Tidy only: the renamed stamp no longer matches the marker.
        let _ = fs::remove_file(marker);
    }
    Ok(())
}

/// The daemon's `cdhash` is its running image's (Codex r3 #6, slice 7). A
/// 0.3.6 daemon advertises only `daemon.cdhash`, whose value is a
/// `codesign` of the file at its path and proves nothing once the file was
/// replaced.
pub const CDHASH_RUNNING_FEATURE: &str = "daemon.cdhash_running";

/// What one `daemon_status` reply proves about the bundled build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Serving {
    /// Same version, and the running image's hash (feature
    /// [`CDHASH_RUNNING_FEATURE`]) equals the bundle's.
    Match,
    /// Another version, or another running-image hash.
    Mismatch,
    /// Nothing proven either way (no version, an older daemon without the
    /// running hash, no hash on either side).
    Unconfirmed,
}

pub fn reports_running_hash(status: &serde_json::Value) -> bool {
    status["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|f| f == CDHASH_RUNNING_FEATURE))
}

pub fn serving_verdict(status: &serde_json::Value, bundle: &RegistrationStamp) -> Serving {
    match status["version"].as_str() {
        None => return Serving::Unconfirmed,
        Some(version) if version != bundle.version => return Serving::Mismatch,
        Some(_) => {}
    }
    if !reports_running_hash(status) {
        return Serving::Unconfirmed;
    }
    match (status["cdhash"].as_str(), bundle.cdhash.as_deref()) {
        (Some(theirs), Some(ours)) if ours.eq_ignore_ascii_case(theirs) => Serving::Match,
        (Some(_), Some(_)) => Serving::Mismatch,
        _ => Serving::Unconfirmed,
    }
}

/// A serving daemon is proven to be the bundled build ([`Serving::Match`]).
pub fn serving_matches(status: &serde_json::Value, bundle: &RegistrationStamp) -> bool {
    serving_verdict(status, bundle) == Serving::Match
}

/// The one place a reply becomes stamp evidence: a [`Serving::Match`] from
/// the process launchd runs for the job (`owned_pid`, read after the reply)
/// records the bundle; any other reply removes a stamp (it no longer
/// describes what serves). Codex l2r1 #6: a matching responder that is not
/// launchd's process for the job (a separately started daemon, a stopped
/// job) proves nothing about the registration. No reply (`None`) is no
/// evidence: the stamp is left as it is.
pub fn apply_evidence(
    home: &Path,
    status: Option<&serde_json::Value>,
    bundle: &RegistrationStamp,
    owned_pid: Option<u32>,
) {
    let Some(status) = status else {
        return;
    };
    let owned = owned_pid.is_some_and(|pid| status["pid"].as_u64() == Some(u64::from(pid)));
    if owned && serving_verdict(status, bundle) == Serving::Match {
        let _ = write_stamp(home, bundle);
    } else {
        forget_stamp(home);
    }
}

/// Every app flow that unloads or loads the daemon's job (Codex r3 #6,
/// mythos plan slice 9, peilin's decision 2). Each one drops the stamp
/// itself, right before it dispatches, through [`drop_stamp_before`]; the
/// enumerating test in this module fails when a dispatch site has no drop or
/// a variant is never used. Not a side effect of `Launchctl::run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistrationChange {
    /// Set up's first `bootstrap`.
    SetupBootstrap,
    /// Start's `bootstrap` of an unloaded job.
    StartBootstrap,
    /// Supervisor / Start re-register of a loaded, stopped job.
    Reregister,
    /// Supervisor / Start `bootstrap` of an unloaded job.
    BootstrapUnloaded,
    /// Restart's disable + bootout of the stopped job.
    RestartReregister,
    /// Restart's enable + bootstrap after the unload.
    RestartBootstrap,
    /// Restart's heal after two unloaded reads.
    RestartHeal,
    /// Move's bootout.
    MoveBootout,
    /// Move's bootstrap.
    MoveBootstrap,
    /// Install's (and rollback's) bootout.
    InstallBootout,
    /// Install's (and rollback's / resume's) bootstrap.
    InstallBootstrap,
}

impl RegistrationChange {
    pub const ALL: [RegistrationChange; 11] = [
        Self::SetupBootstrap,
        Self::StartBootstrap,
        Self::Reregister,
        Self::BootstrapUnloaded,
        Self::RestartReregister,
        Self::RestartBootstrap,
        Self::RestartHeal,
        Self::MoveBootout,
        Self::MoveBootstrap,
        Self::InstallBootout,
        Self::InstallBootstrap,
    ];
}

/// Drop the stamp beside `update_json` before `change` dispatches: from
/// here until a serving daemon proves the bundle ([`apply_evidence`]),
/// nothing claims which build the registration runs.
pub fn drop_stamp_before(update_json: &Path, change: RegistrationChange) {
    #[cfg(test)]
    if let Some(home) = std::env::var_os("HOME") {
        // A test must never reach the live install's stamp.
        assert!(
            !update_json.starts_with(Path::new(&home).join("Library")),
            "{change:?} would drop a real stamp at {}",
            update_json.display()
        );
    }
    let _ = change;
    invalidate(&update_json.with_file_name(STAMP_NAME));
}

/// Remove the stamp: the registration changed and nothing has proven yet
/// which build it runs. Never fails open ([`invalidate`]).
pub fn forget_stamp(home: &Path) {
    invalidate(&stamp_path(home));
}

/// The one serving-build check every stamp writer uses (Restart, Install,
/// the supervisor): ask the daemon at this home's socket, then launchd for
/// the job's PID, and record the bundle only when launchd's process proves
/// it serves that build; otherwise forget the previous stamp, which
/// described the registration before the change.
pub fn record_serving(
    home: &Path,
    bundle: &RegistrationStamp,
    program: &Path,
    service: &dyn ServiceManager,
) {
    let socket = crate::socket::socket_for_home(home);
    match daemon_status(&socket) {
        Some(status) => {
            let owned = owned_pid_for(&status, bundle, service, home, program);
            apply_evidence(home, Some(&status), bundle, owned)
        }
        // Called right after a registration change: the old stamp is stale
        // even when the daemon does not answer yet.
        None => forget_stamp(home),
    }
}

fn io_error<E: std::fmt::Display>(error: E) -> GuiError {
    GuiError::new(
        Code::Unknown,
        format!("Could not record the daemon registration: {error}"),
        json!({"reason": "daemon_registration"}),
    )
}

/// launchd's view of the job, for [`supervise`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// launchd does not have the label.
    Unloaded,
    /// Loaded with a process.
    Running,
    /// Loaded with no process; `failed` when it last ended on a signal or a
    /// non-zero exit (launchd's own respawn handles those).
    Stopped { failed: bool },
}

/// What the supervisor does about the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supervise {
    /// Up, starting, not ours to start, or left to launchd.
    Leave,
    /// The same build, loaded with no process after a clean exit: start it.
    Kickstart,
    /// A different or unrecorded build, or an unloaded job: bootstrap the
    /// current plist (a kickstart would run a changed binary under the old
    /// registration).
    Reregister,
    /// `git-strata daemon stop`: unloaded after a SIGTERM, whatever the
    /// recorded build. It stays stopped until Start.
    StayStopped,
}

/// The supervisor's facts. Any daemon reply, including Busy, is `up`.
#[derive(Debug, Clone, Copy)]
pub struct Observed<'a> {
    pub up: bool,
    pub has_plist: bool,
    pub disabled: bool,
    pub job: Job,
    /// `last_shutdown.json` `mode`: `stop`, `hold`, `restart` or `sigterm`.
    pub last_shutdown: Option<&'a str>,
    /// The last registration this app recorded is the bundled daemon.
    pub same_build: bool,
    /// A CLI `daemon stop` recorded its intent ([`STOP_INTENT`]).
    pub stop_intent: bool,
    /// The app's own unload evidence matches the current shutdown record
    /// ([`reregister_journal::app_unloaded`]): an older `sigterm` record is
    /// then not a CLI stop.
    pub app_unloaded: bool,
    /// The app's own bootstrap landed and no daemon has shut down since
    /// ([`reregister_journal::external_unload`]): an unloaded job is then
    /// someone else's bootout of it.
    pub external_unload: bool,
}

/// Decision table (fable report Rule 3; peilin: auto-start in every case
/// except an explicit CLI stop). A disabled label is a fence a flow owns
/// (its journal reconciles it), so it is left alone; a crash is launchd's.
pub fn supervise(o: &Observed) -> Supervise {
    if o.up || !o.has_plist || o.disabled {
        return Supervise::Leave;
    }
    // A recorded CLI stop holds in every job state until Start.
    if o.stop_intent {
        return Supervise::StayStopped;
    }
    match o.job {
        Job::Running => Supervise::Leave,
        // Codex l2r1 #3: a frozen CLI's bootout of the job the app just
        // loaded, before it ran: no new shutdown record, whatever mode the
        // earlier one had.
        Job::Unloaded if o.external_unload => Supervise::StayStopped,
        // An explicit stop wins over a changed or unrecorded build: an
        // unloaded job after a SIGTERM stays stopped until Start (a stale
        // stamp must never reverse a CLI stop). Frozen CLIs record no
        // intent, so this is their only signal; it does not apply when the
        // app's own interrupted re-register unloaded the job.
        Job::Unloaded if o.last_shutdown == Some("sigterm") && !o.app_unloaded => {
            Supervise::StayStopped
        }
        _ if !o.same_build => Supervise::Reregister,
        Job::Unloaded => Supervise::Reregister,
        Job::Stopped { failed: true } => Supervise::Leave,
        Job::Stopped { failed: false } => Supervise::Kickstart,
    }
}

/// `git-strata daemon stop`'s recorded intent, next to `last_shutdown.json`
/// (the CLI writes it under the launch gate before booting out, also
/// against an unloaded job; `daemon start` and the app's Start remove it).
pub const STOP_INTENT: &str = strata_client::launch_gate::STOP_INTENT;

pub use strata_client::launch_gate::LaunchGate;

/// How long the app waits for a CLI start/stop to release the launch gate.
pub const GATE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(15)
};

/// Strict read for a display or a decision: an unreadable intent counts as
/// recorded (Codex r3 #1: marker I/O failures are never "no stop").
pub fn stop_intended(config_dir: &Path) -> bool {
    strata_client::launch_gate::stop_intended(config_dir).unwrap_or(true)
}

/// Take the cross-process launch gate the CLI's `daemon stop` holds.
pub fn acquire_gate(config_dir: &Path) -> Result<LaunchGate, GuiError> {
    LaunchGate::acquire(config_dir, GATE_WAIT).map_err(|e| {
        GuiError::new(
            Code::Busy,
            "A daemon start or stop from the command line has not finished",
            json!({"reason": "launch_in_flight", "error": e.to_string()}),
        )
    })
}

/// The launch gate refused before any launchctl child ran: a recorded CLI
/// stop, a gate or label change still in flight, or an in-flight marker
/// that could not be written. Nothing can land; the caller may retry.
pub fn gate_refused(error: &GuiError) -> bool {
    matches!(
        error.reason(),
        Some("cli_stopped" | "launch_in_flight" | "launch_marker_unwritable")
    )
}

pub fn cli_stopped() -> GuiError {
    GuiError::new(
        Code::Busy,
        "The daemon was stopped with `git-strata daemon stop`; it stays stopped until Start",
        json!({"reason": "cli_stopped"}),
    )
}

/// Codex r3 #1: every launch the app dispatches on its own runs here: under
/// the launch gate, after a strict intent read. A CLI stop is then wholly
/// before (no launch) or wholly after it (its bootout unloads the job).
pub fn gated_launch<T>(
    config_dir: &Path,
    service: &dyn ServiceManager,
    dispatch: impl FnOnce() -> Result<T, GuiError>,
) -> Result<T, GuiError> {
    let gate = acquire_gate(config_dir)?;
    launch_under(&gate, service, dispatch)
}

/// How long a launch holds the gate in all, from its intent read to its
/// launchctl child's exit (Codex l2r1 #2): well below the CLI stop's 30 s
/// gate wait, so settling never makes a stop wait out the app. A child
/// still running then is left to answer, holding its launchctl slot, until
/// its hard ceiling (SIGTERM at 60 s, SIGKILL 10 s later); the in-flight
/// marker covers the rest. A dispatch that itself overruns (a hung child is
/// reported at its 15 s deadline) still ends the hold right after it, and a
/// stop past its own wait goes ahead of the gate anyway.
pub const LAUNCH_SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_secs(20)
};

/// The part of [`LAUNCH_SETTLE`] a launch waits, before dispatch, for an
/// earlier label change to settle; past it the launch is refused
/// (`launch_in_flight`, retryable).
const PRE_SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(2)
};

fn settled(service: &dyn ServiceManager, budget: Duration) -> bool {
    let began = Instant::now();
    loop {
        if matches!(service.mutation_outstanding(AGENT_LABEL), Ok(false)) {
            return true;
        }
        if began.elapsed() >= budget {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub(crate) fn launch_unsettled() -> GuiError {
    GuiError::new(
        Code::Busy,
        "An earlier launchctl change of the daemon's launch agent is still running",
        json!({"reason": "launch_in_flight", "step": "mutation_outstanding"}),
    )
}

/// [`gated_launch`] under a gate the caller already holds (Start). Slice 1b:
/// no launch is dispatched while an earlier label mutation can still land,
/// and the gate is kept after dispatch until the launchctl child exited. A
/// child still running after [`LAUNCH_SETTLE`] (or an app that died during
/// it) leaves the in-flight marker, written before dispatch, which `daemon
/// stop` waits out for at most the launchctl ceiling; past it the stop goes
/// ahead and re-checks for a late landing (mythos plan slice 4).
pub fn launch_under<T>(
    gate: &LaunchGate,
    service: &dyn ServiceManager,
    dispatch: impl FnOnce() -> Result<T, GuiError>,
) -> Result<T, GuiError> {
    launch_settling(gate, service, LAUNCH_SETTLE, dispatch)
}

fn launch_settling<T>(
    gate: &LaunchGate,
    service: &dyn ServiceManager,
    hold: Duration,
    dispatch: impl FnOnce() -> Result<T, GuiError>,
) -> Result<T, GuiError> {
    let began = Instant::now();
    if gate.stop_intended().unwrap_or(true) {
        return Err(cli_stopped());
    }
    if !settled(service, PRE_SETTLE.min(hold)) {
        return Err(launch_unsettled());
    }
    // Written before dispatch, so an app that dies while its child still
    // runs (the gate goes with the process) leaves the marker behind; it is
    // removed only once the child is seen gone. Codex l2r1 #1: no marker,
    // no dispatch (a child nobody accounts for could land after a stop).
    gate.mark_inflight().map_err(marker_unwritable)?;
    let result = dispatch();
    if settled(service, hold.saturating_sub(began.elapsed())) {
        let _ = gate.clear_inflight();
    }
    result
}

fn marker_unwritable(error: std::io::Error) -> GuiError {
    GuiError::new(
        Code::Unknown,
        "The daemon launch could not be recorded for `git-strata daemon stop`",
        json!({"reason": "launch_marker_unwritable", "error": error.to_string()}),
    )
}

/// The recorded CLI stop's bytes (`None`: none), as a Start, recovery Start
/// or Setup click sees it on entry. Strict: an unreadable intent is an
/// error, never "no stop".
pub fn read_stop_intent(config_dir: &Path) -> Result<Option<Vec<u8>>, GuiError> {
    let path = config_dir.join(STOP_INTENT);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GuiError::new(
            Code::Unknown,
            "The recorded `git-strata daemon stop` could not be read",
            json!({"reason": "stop_intent_unreadable", "error": e.to_string()}),
        )),
    }
}

/// Codex l2r2 #2 / l2r3 #1: under a gate the caller holds, lift only the
/// CLI stop the click observed at entry (`at_entry`, from
/// [`read_stop_intent`]). A stop recorded since (a new one, or one that
/// replaced the observed one) holds: `cli_stopped`, nothing removed.
pub fn lift_observed_stop(
    gate: &LaunchGate,
    config_dir: &Path,
    at_entry: Option<&[u8]>,
) -> Result<(), GuiError> {
    match read_stop_intent(config_dir)? {
        None => Ok(()),
        Some(now) if at_entry == Some(now.as_slice()) => gate.clear_stop_intent().map_err(|e| {
            GuiError::new(
                Code::Unknown,
                "The recorded `git-strata daemon stop` could not be removed",
                json!({"reason": "stop_intent_unwritable", "error": e.to_string()}),
            )
        }),
        Some(_) => Err(cli_stopped()),
    }
}

/// The user asked the app to start the daemon: the CLI stop observed when
/// they clicked no longer holds ([`lift_observed_stop`]). The caller keeps
/// the gate until its own launch was dispatched.
pub fn supersede_stop_intent(
    config_dir: &Path,
    at_entry: Option<&[u8]>,
) -> Result<LaunchGate, GuiError> {
    let gate = acquire_gate(config_dir)?;
    lift_observed_stop(&gate, config_dir, at_entry)?;
    Ok(gate)
}

/// Codex l2r3 #1: inside a gated dispatch, after a label `enable` and right
/// before `bootstrap`. A slow `enable` can outlast the CLI stop's gate
/// wait, so the stop goes ahead without the gate; its intent is then on
/// disk and the bootstrap is not sent.
pub fn recheck_stop(config_dir: &Path) -> Result<(), GuiError> {
    if stop_intended(config_dir) {
        return Err(cli_stopped());
    }
    Ok(())
}

/// The config dir (socket's parent) for a login home.
pub fn config_dir_for_home(home: &Path) -> PathBuf {
    crate::socket::socket_for_home(home)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn last_shutdown(config_dir: &Path) -> Option<serde_json::Value> {
    use std::io::Read;
    let mut text = String::new();
    fs::File::open(config_dir.join("last_shutdown.json"))
        .ok()?
        .take(65536)
        .read_to_string(&mut text)
        .ok()?;
    serde_json::from_str(&text).ok()
}

/// Which shutdown `last_shutdown.json` describes: its `epoch` (one per
/// daemon run), else its `at`.
pub fn last_shutdown_identity(config_dir: &Path) -> Option<String> {
    let value = last_shutdown(config_dir)?;
    value["epoch"]
        .as_str()
        .or_else(|| value["at"].as_str())
        .map(str::to_owned)
}

/// The daemon's `last_shutdown.json` mode, next to its socket.
pub fn last_shutdown_mode(config_dir: &Path) -> Option<String> {
    last_shutdown(config_dir)?["mode"]
        .as_str()
        .map(str::to_owned)
}

/// Drop a loaded-but-stopped job and bootstrap the current plist.
/// Kickstart would exec the new binary under the previous launch constraint.
/// The disable..enable window is journaled in `update.json` first.
pub fn reregister_down_daemon(
    service: &dyn ServiceManager,
    plist: &Path,
    journal: &TxnStore,
    config_dir: &Path,
) -> Result<(), GuiError> {
    reregister_down_daemon_gated(
        service,
        plist,
        journal,
        config_dir,
        None,
        None,
        &IfUnloaded::Bootstrap,
    )
}

/// What a re-register does when launchd no longer has the job at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IfUnloaded {
    /// The caller saw it unloaded too: bootstrap it (journaled).
    Bootstrap,
    /// The caller saw the job loaded (Start, which watched it; a supervisor
    /// pass that read it loaded and pidless): it was booted out by someone
    /// else since (a 0.3.4-0.3.6 CLI stop records no intent). It is left
    /// unloaded (`cli_stopped`) and the stop is kept as unload evidence
    /// with `baseline`, the shutdown record seen at that observation
    /// (Codex l3r1 #3).
    Hold { baseline: Option<String> },
}

/// [`reregister_down_daemon`] for a caller that already holds the launch
/// gate (`held`, Start); otherwise the launch takes it. With `program`
/// (the supervisor), the plist must still name it inside the gated
/// dispatch, right before `bootstrap` (Codex l2r1 #5). With
/// [`IfUnloaded::Hold`] (the caller saw the job loaded), a job that is no
/// longer loaded at all was booted out by someone else (a 0.3.4-0.3.6 CLI
/// stop, Codex l2r3 #3): it is left unloaded (`cli_stopped`), never
/// bootstrapped, and the stop is recorded for the supervisor.
pub fn reregister_down_daemon_gated(
    service: &dyn ServiceManager,
    plist: &Path,
    journal: &TxnStore,
    config_dir: &Path,
    held: Option<&LaunchGate>,
    program: Option<&Path>,
    if_unloaded: &IfUnloaded,
) -> Result<(), GuiError> {
    let launch = |dispatch: &dyn Fn() -> Result<(), GuiError>| match held {
        Some(gate) => launch_under(gate, service, dispatch),
        None => gated_launch(config_dir, service, dispatch),
    };
    let state = agent_state(service, plist)?;
    match state {
        AgentState::NotInstalled | AgentState::Foreign => {
            return Err(GuiError::plist_missing(plist));
        }
        AgentState::Loaded => {
            if loaded_pid(service)?.is_some() {
                return Err(GuiError::new(
                    Code::Busy,
                    "The daemon is still running",
                    json!({"reason": "daemon_still_running"}),
                ));
            }
            // A label disabled before this flow is refused before anything
            // changes: the helpers below enable it on success and on most
            // failures, so re-registering would lift a disable the user (or
            // another tool) set. Restart and Install refuse it the same way.
            if service.print_disabled(AGENT_LABEL)? {
                return Err(GuiError::new(
                    Code::Unsupported,
                    "The daemon's launch agent is disabled",
                    json!({"reason": "agent_disabled"}),
                ));
            }
            // The shutdown record seen with the job loaded: the caller's
            // observation, else this flow's own read above.
            let seen = match if_unloaded {
                IfUnloaded::Hold { baseline } => baseline.clone(),
                IfUnloaded::Bootstrap => last_shutdown_identity(config_dir),
            };
            reregister_journal::begin_known(journal, true, plist, config_dir)?;
            #[cfg(test)]
            service.test_point("reregister_journaled");
            drop_stamp_before(journal.path(), RegistrationChange::Reregister);
            let dispatched = Cell::new(false);
            let result = disable_and_bootout_seen_loaded(service)
                .and_then(|()| wait_unloaded(service, UNLOAD_WAIT))
                .and_then(|()| {
                    let _ = reregister_journal::advance_unloaded(journal, config_dir);
                    launch(&|| {
                        service.enable(AGENT_LABEL)?;
                        recheck_stop(config_dir)?;
                        journaled_bootstrap(
                            service,
                            plist,
                            program,
                            config_dir,
                            journal,
                            &dispatched,
                        )
                    })
                });
            // Every exit after the disable must leave the label enabled:
            // recovery and Start both treat a disabled label as a fence. A
            // CLI stop seen at the gate leaves the job unloaded, enabled.
            match result {
                Ok(()) => {
                    let _ = reregister_journal::mark_bootstrapped(journal);
                    reregister_journal::settle(journal, service);
                }
                Err(mut error) => {
                    reregister_journal::launch_failed(journal, service, dispatched.get(), &error);
                    reregister_journal::unwind(journal, service);
                    if error.detail["observed"] == json!("unloaded")
                        && let Err(e) = reregister_journal::note_external_stop_since(
                            journal,
                            config_dir,
                            seen.as_deref(),
                        )
                    {
                        error.detail["evidence_error"] = json!(e.to_string());
                    }
                    return Err(error);
                }
            }
        }
        AgentState::Installed if let IfUnloaded::Hold { baseline } = if_unloaded => {
            let mut error = unloaded_elsewhere();
            if let Err(e) = reregister_journal::note_external_stop_since(
                journal,
                config_dir,
                baseline.as_deref(),
            ) {
                error.detail["evidence_error"] = json!(e.to_string());
            }
            return Err(error);
        }
        AgentState::Installed => {
            // Codex r3 #3: never enable here (a disabled label is a fence
            // someone owns), and journal the bootstrap: a timed-out child
            // can still land, so the record stays until none is running.
            if service.print_disabled(AGENT_LABEL)? {
                return Err(GuiError::new(
                    Code::Unsupported,
                    "The daemon's launch agent is disabled",
                    json!({"reason": "agent_disabled"}),
                ));
            }
            bootstrap_journaled(
                service,
                plist,
                program,
                journal,
                config_dir,
                held,
                RegistrationChange::BootstrapUnloaded,
            )?;
        }
    }
    Ok(())
}

/// Codex l2r3 #3: the job the app watched (or verified) was loaded and is
/// now absent from launchd: someone else booted it out (a 0.3.4-0.3.6 CLI
/// `daemon stop` records no intent). It stays stopped until Start.
pub fn unloaded_elsewhere() -> GuiError {
    let mut error = cli_stopped();
    error.detail["observed"] = json!("unloaded");
    error
}

/// Codex l2r2 #4 / l2r3 #3: bootstrap an installed, unloaded job (the
/// supervisor's first bootstrap, Start, first Setup) with launch evidence
/// and its shutdown baseline, so a frozen CLI's bootout of the job this
/// loads, before its daemon records anything, holds
/// ([`reregister_journal::external_unload`]). Under `held`, else the gate is
/// taken here. A record of another flow refuses before anything changes.
pub fn bootstrap_journaled(
    service: &dyn ServiceManager,
    plist: &Path,
    program: Option<&Path>,
    journal: &TxnStore,
    config_dir: &Path,
    held: Option<&LaunchGate>,
    change: RegistrationChange,
) -> Result<(), GuiError> {
    reregister_journal::begin_bootstrap(journal, plist, config_dir)?;
    drop_stamp_before(journal.path(), change);
    let dispatched = Cell::new(false);
    let dispatch =
        || journaled_bootstrap(service, plist, program, config_dir, journal, &dispatched);
    let result = match held {
        Some(gate) => launch_under(gate, service, dispatch),
        None => gated_launch(config_dir, service, dispatch),
    };
    match &result {
        Ok(()) => {
            let _ = reregister_journal::mark_bootstrapped(journal);
        }
        Err(error) => reregister_journal::launch_failed(journal, service, dispatched.get(), error),
    }
    reregister_journal::settle(journal, service);
    result
}

/// launchd's PID for this home's registration, read after `status` and
/// only when that reply would otherwise prove the bundle (no launchctl call
/// for other replies). Codex l2r2 #6: from one dump, the job must name this
/// login's plist (the ownership-aware parser) and run `program`; a foreign
/// same-label job, or one running another copy of the build, has no PID
/// that can vouch for the stamp.
fn owned_pid_for(
    status: &serde_json::Value,
    bundle: &RegistrationStamp,
    service: &dyn ServiceManager,
    home: &Path,
    program: &Path,
) -> Option<u32> {
    if serving_verdict(status, bundle) != Serving::Match {
        return None;
    }
    let dump = service.print(AGENT_LABEL).ok()??;
    let pid = crate::service::launchctl::printed_owned_pid(&dump, &plist_for_home(home))??;
    let expected = program.canonicalize().ok()?;
    let loaded = Path::new(printed_program(&dump)?).canonicalize().ok()?;
    (loaded == expected).then_some(pid)
}

fn loaded_pid(service: &dyn ServiceManager) -> Result<Option<u32>, GuiError> {
    Ok(service
        .print(AGENT_LABEL)?
        .as_deref()
        .and_then(printed_pid)
        .flatten())
}

fn wait_unloaded(service: &dyn ServiceManager, budget: Duration) -> Result<(), GuiError> {
    let began = Instant::now();
    loop {
        if service.print(AGENT_LABEL)?.is_none() {
            return Ok(());
        }
        if began.elapsed() >= budget {
            return Err(GuiError::new(
                Code::Busy,
                "The launch agent did not unload after re-registration",
                json!({"reason": "bootout_still_loaded"}),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn bundled_stamp(
    home: &Path,
    daemon_version_output: &str,
    cdhash: Option<String>,
) -> Option<RegistrationStamp> {
    let version = daemon_version_output
        .trim()
        .strip_prefix("git-stratad ")
        .filter(|version| !version.is_empty())?;
    let _ = home;
    Some(RegistrationStamp::from_bundle(version, cdhash))
}

pub fn plist_exists(home: &Path) -> bool {
    plist_for_home(home).is_file()
}

/// Any reply from the daemon, including Busy or a store/TCC wait, is "up".
/// Only an explicit down or a missing socket is "down".
enum Probe {
    Down,
    /// Up; the reply when it was a readable status.
    Up(Option<serde_json::Value>),
}

fn probe_status(socket: &Path) -> Probe {
    match strata_client::call_within(
        socket,
        "daemon_status",
        json!({"verify": false}),
        strata_client::Kind::Read,
        Duration::from_secs(2),
    ) {
        Ok(status) => Probe::Up(Some(status)),
        Err(strata_client::CallError::Down(_)) => Probe::Down,
        Err(_) => Probe::Up(None),
    }
}

fn daemon_status(socket: &Path) -> Option<serde_json::Value> {
    strata_client::call_within(
        socket,
        "daemon_status",
        json!({"verify": false}),
        strata_client::Kind::Read,
        Duration::from_secs(2),
    )
    .ok()
}

/// launchd's view of the job, with the plist a loaded job came from
/// (Codex l3r2: ownership is kept from this first read, so only the app's
/// own job's later disappearance can count as a stop of it).
fn job(service: &dyn ServiceManager) -> Result<Option<(Job, Option<PathBuf>)>, GuiError> {
    let Some(dump) = service.print(AGENT_LABEL)? else {
        return Ok(Some((Job::Unloaded, None)));
    };
    let path = printed_path(&dump).map(PathBuf::from);
    Ok(match (printed_pid(&dump), printed_failed_exit(&dump)) {
        (Some(Some(_)), _) => Some((Job::Running, path)),
        (Some(None), Some(failed)) => Some((Job::Stopped { failed }, path)),
        // An inconclusive dump proves nothing; leave the job alone.
        _ => None,
    })
}

fn plist_mismatch(found: Option<&Path>, expected: &Path) -> GuiError {
    GuiError::new(
        Code::Unsupported,
        "The loaded launch agent is not the app's, so the app did not start it",
        json!({
            "reason": "agent_plist_mismatch",
            "found": found.map(|p| p.display().to_string()),
            "expected": expected.display().to_string(),
        }),
    )
}

/// Codex l3r2 #1: the app's own job, seen loaded by this pass, is gone:
/// someone else booted it out (a 0.3.4-0.3.6 CLI stop records no intent).
/// The stop is kept as unload evidence with `baseline`, the shutdown record
/// seen at that observation, so the next pass leaves it down too.
fn seen_loaded_then_gone(
    home: &Path,
    config_dir: &Path,
    baseline: Option<&str>,
) -> Result<Supervise, GuiError> {
    reregister_journal::note_external_stop_since(&journal(home), config_dir, baseline)?;
    Ok(Supervise::StayStopped)
}

/// The `update.json` store next to the registration stamp.
pub fn journal(home: &Path) -> TxnStore {
    TxnStore::new(crate::update::cache::path(home))
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// The program the plist would run (`Program` or `ProgramArguments[0]`).
#[cfg(target_os = "macos")]
pub(crate) fn plist_program(plist: &Path) -> Option<PathBuf> {
    let bytes = fs::read(plist).ok()?;
    let plist = crate::update::bundle::decode_move_plist(&bytes).ok()?;
    crate::update::move_daemon::effective_program(&plist).map(Path::to_path_buf)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn plist_program(_plist: &Path) -> Option<PathBuf> {
    None
}

/// Codex r3 #5 (mythos plan slice 6): the plist a re-register or heal is
/// about to bootstrap must name `program` (the app's bundled daemon). An
/// unreadable plist proves nothing and refuses too.
pub(crate) fn check_plist_program(plist: &Path, program: &Path) -> Result<(), GuiError> {
    let planned = plist_program(plist);
    if planned.as_deref().is_some_and(|p| same_file(p, program)) {
        Ok(())
    } else {
        Err(program_mismatch(planned.as_deref(), program))
    }
}

/// Codex l2r3 #4: the plist names no program the app can read, so there
/// is no identity to verify at dispatch: it is never bootstrapped.
pub(crate) fn program_unreadable(plist: &Path) -> GuiError {
    GuiError::new(
        Code::Unsupported,
        "The launch agent's program could not be read, so the app did not start it",
        json!({
            "reason": "agent_program_mismatch",
            "found": null,
            "plist": plist.display().to_string(),
        }),
    )
}

/// A LaunchAgent plist that runs `program` (tests of the flows above).
#[cfg(test)]
pub(crate) fn write_test_plist(plist: &Path, program: &Path) {
    use crate::update::move_daemon::PlistValue;
    let mut doc = crate::update::move_daemon::Plist::new();
    doc.insert("Label".into(), PlistValue::String(AGENT_LABEL.into()));
    doc.insert(
        "ProgramArguments".into(),
        PlistValue::Array(vec![PlistValue::String(program.display().to_string())]),
    );
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(
        plist,
        crate::update::bundle::encode_move_plist(&doc).unwrap(),
    )
    .unwrap();
}

fn program_mismatch(found: Option<&Path>, expected: &Path) -> GuiError {
    GuiError::new(
        Code::Unsupported,
        "The launch agent runs another daemon, so the app did not start it",
        json!({
            "reason": "agent_program_mismatch",
            "found": found.map(|p| p.display().to_string()),
            "expected": expected.display().to_string(),
        }),
    )
}

/// After a start, wait up to `wait` for the daemon to serve, and record
/// the registration only once it serves the bundled build.
fn stamp_when_serving(
    home: &Path,
    socket: &Path,
    bundle: &RegistrationStamp,
    program: &Path,
    wait: Duration,
    service: &dyn ServiceManager,
) {
    let began = Instant::now();
    loop {
        if let Some(status) = daemon_status(socket) {
            let owned = owned_pid_for(&status, bundle, service, home, program);
            apply_evidence(home, Some(&status), bundle, owned);
            return;
        }
        if began.elapsed() >= wait {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// How long a supervisor pass waits for a started daemon to serve before
/// it gives up on recording the registration (the next pass records it).
pub const SERVE_WAIT: Duration = Duration::from_secs(30);

/// One supervisor pass: start the daemon if it is down and the table says
/// so. `program` is the bundled daemon; a job or plist that runs anything
/// else is never started. Returns what it decided (and did).
pub fn recover_sync(
    home: &Path,
    socket: &Path,
    service: &dyn ServiceManager,
    bundle: RegistrationStamp,
    program: &Path,
    serve_wait: Duration,
) -> Result<Supervise, GuiError> {
    // One probe both decides "up" and is the stamp evidence: a second call
    // could reach another daemon, or none.
    match probe_status(socket) {
        Probe::Down => {}
        Probe::Up(status) => {
            // Any contrary reply drops a positive stamp (Codex r3 #6), and
            // so does a matching one from a process launchd does not run
            // for the job (Codex l2r1 #6).
            let owned = status
                .as_ref()
                .and_then(|status| owned_pid_for(status, &bundle, service, home, program));
            apply_evidence(home, status.as_ref(), &bundle, owned);
            return Ok(Supervise::Leave);
        }
    }
    let plist = plist_for_home(home);
    let Some((job, loaded_from)) = job(service)? else {
        return Ok(Supervise::Leave);
    };
    let owned = loaded_from.as_deref().is_none_or(|p| same_file(p, &plist));
    // A failed disabled-state read must not be treated as "enabled": the
    // following enable would undo a disable the user set.
    let disabled = match service.print_disabled(AGENT_LABEL) {
        Ok(disabled) => disabled,
        Err(_) => return Ok(Supervise::Leave),
    };
    let config_dir = socket.parent().unwrap_or(Path::new("/"));
    let mode = last_shutdown_mode(config_dir);
    // Codex l3r1 #3: the shutdown record seen with this observation; a job
    // seen loaded here and gone at the re-register's own read was booted
    // out by someone else since.
    let baseline = last_shutdown_identity(config_dir);
    let decision = supervise(&Observed {
        up: false,
        has_plist: plist.is_file(),
        disabled,
        job,
        last_shutdown: mode.as_deref(),
        same_build: read_stamp(home).is_some_and(|stamp| stamp.matches(&bundle)),
        stop_intent: stop_intended(config_dir),
        app_unloaded: reregister_journal::app_unloaded(&journal(home), config_dir),
        external_unload: reregister_journal::external_unload(&journal(home), config_dir),
    });
    match decision {
        Supervise::Leave | Supervise::StayStopped => return Ok(decision),
        // Codex l3r2 regression: a job loaded from another plist is not the
        // app's to start, nor to record as stopped when it goes (the
        // documented repair removes it); a later pass starts the owned plist.
        _ if !owned => return Err(plist_mismatch(loaded_from.as_deref(), &plist)),
        Supervise::Kickstart => {
            // One read for the final check (Codex l3r2 #1): the app's job
            // seen loaded above and now gone was booted out by someone else.
            let Some(dump) = service.print(AGENT_LABEL)? else {
                return seen_loaded_then_gone(home, config_dir, baseline.as_deref());
            };
            let loaded = printed_program(&dump).map(PathBuf::from);
            if !loaded.as_deref().is_some_and(|p| same_file(p, program)) {
                return Err(program_mismatch(loaded.as_deref(), program));
            }
            // The loaded job must also come from our plist: a foreign
            // same-label plist can point at the bundled executable.
            let loaded_plist = printed_path(&dump).map(PathBuf::from);
            if !loaded_plist
                .as_deref()
                .is_some_and(|p| same_file(p, &plist))
            {
                return Err(plist_mismatch(loaded_plist.as_deref(), &plist));
            }
            if let Err(error) = gated_launch(config_dir, service, || service.kickstart(AGENT_LABEL))
            {
                // A kickstart sent to a job launchd no longer has: the same
                // stop. (A refused gate sent nothing; a CLI holds it.)
                if !gate_refused(&error) && matches!(service.print(AGENT_LABEL), Ok(None)) {
                    return seen_loaded_then_gone(home, config_dir, baseline.as_deref());
                }
                return Err(error);
            }
        }
        Supervise::Reregister => {
            check_plist_program(&plist, program)?;
            let if_unloaded = if job == Job::Unloaded {
                IfUnloaded::Bootstrap
            } else {
                IfUnloaded::Hold { baseline }
            };
            match reregister_down_daemon_gated(
                service,
                &plist,
                &journal(home),
                config_dir,
                None,
                Some(program),
                &if_unloaded,
            ) {
                Err(e) if e.detail["observed"] == json!("unloaded") => {
                    return Ok(Supervise::StayStopped);
                }
                other => other?,
            }
        }
    }
    stamp_when_serving(home, socket, &bundle, program, serve_wait, service);
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GuiError;
    use crate::service::launchctl::BootoutTarget;
    use std::sync::Mutex;

    fn bundle() -> RegistrationStamp {
        RegistrationStamp::from_bundle("0.3.6", Some("1a554a3d".into()))
    }

    fn old() -> RegistrationStamp {
        RegistrationStamp::from_bundle("0.3.5", Some("bf3cf246".into()))
    }

    fn observed(job: Job, mode: Option<&'static str>, same_build: bool) -> Observed<'static> {
        Observed {
            up: false,
            has_plist: true,
            disabled: false,
            job,
            last_shutdown: mode,
            same_build,
            stop_intent: false,
            app_unloaded: false,
            external_unload: false,
        }
    }

    #[test]
    fn the_supervisor_starts_a_down_daemon_except_after_a_cli_stop() {
        use Supervise::*;
        let stopped = Job::Stopped { failed: false };
        // An explicit `git-strata daemon stop`: unloaded, SIGTERM, with the
        // same build or a stale/unrecorded stamp.
        for same in [true, false] {
            assert_eq!(
                supervise(&observed(Job::Unloaded, Some("sigterm"), same)),
                StayStopped,
                "same_build={same}"
            );
        }
        // Everything else that is down starts.
        for mode in [None, Some("stop"), Some("hold"), Some("restart")] {
            assert_eq!(
                supervise(&observed(Job::Unloaded, mode, true)),
                Reregister,
                "{mode:?}"
            );
        }
        for mode in [None, Some("stop"), Some("hold"), Some("sigterm")] {
            // A same-build app Stop or a stray signal, loaded with no process.
            assert_eq!(
                supervise(&observed(stopped, mode, true)),
                Kickstart,
                "{mode:?}"
            );
        }
        // A changed or unrecorded build is never kickstarted (an unloaded
        // job after a SIGTERM stays stopped, above).
        for (job, modes) in [
            (Job::Unloaded, &[None][..]),
            (stopped, &[None, Some("sigterm")][..]),
        ] {
            for &mode in modes {
                assert_eq!(
                    supervise(&observed(job, mode, false)),
                    Reregister,
                    "{job:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn the_supervisor_leaves_up_running_disabled_crashed_or_plistless_jobs() {
        let base = observed(Job::Stopped { failed: false }, Some("stop"), false);
        for o in [
            Observed { up: true, ..base },
            Observed {
                job: Job::Running,
                ..base
            },
            Observed {
                disabled: true,
                ..base
            },
            Observed {
                has_plist: false,
                ..base
            },
            Observed {
                job: Job::Stopped { failed: true },
                same_build: true,
                ..base
            },
        ] {
            assert_eq!(supervise(&o), Supervise::Leave, "{o:?}");
        }
    }

    #[test]
    fn cdhash_is_compared_case_insensitively() {
        let recorded = RegistrationStamp::from_bundle("0.3.6", Some("1A554A3D".into()));
        assert!(recorded.matches(&bundle()));
    }

    struct FakeService {
        state: Mutex<AgentState>,
        pid: Mutex<Option<u32>>,
        plist: PathBuf,
        trace: Mutex<Vec<&'static str>>,
        fail_bootout: bool,
        fail_print_after_bootout: bool,
        failed_enables: Mutex<u32>,
        last_exit: Mutex<i64>,
        program: Mutex<Option<PathBuf>>,
        disabled: Mutex<bool>,
        outstanding: Mutex<bool>,
        /// A CLI `daemon stop` that completes right after the app's bootout
        /// (the unloaded interval): its intent lands in this config dir.
        intent_on_bootout: Option<PathBuf>,
        /// The bootstrap's launchctl child outlives its deadline.
        outstanding_after_bootstrap: bool,
        /// `enable` leaves the plist naming this other program.
        swap_on_enable: Mutex<Option<PathBuf>>,
        /// The app dies right after its bootstrap landed (Codex l2r2 #4
        /// crash point): the call panics with the job loaded.
        crash_after_bootstrap: bool,
        /// `bootstrap` fails and loads nothing.
        fail_bootstrap: bool,
        /// Codex l2r3 #2: `bootstrap`'s child outlives its deadline; by the
        /// time the error is classified it has landed the job, a frozen CLI
        /// has booted it out, and the child has exited.
        timeout_bootstrap: bool,
        /// Codex l3r1 #3: a frozen CLI boots the job out right after the
        /// first `print` (the supervisor's observation) returned.
        vanish_after_print: Mutex<bool>,
        /// Codex l3r2 #1: a frozen CLI boots the job out when the flow
        /// reaches this [`ServiceManager::test_point`].
        vanish_at: Mutex<Option<&'static str>>,
        /// Codex l3r3 #2: the app's own `bootout` child unloads the job but
        /// outlives its deadline: the adapter reports a dispatched failure.
        timeout_bootout: bool,
    }

    fn store(dir: &tempfile::TempDir) -> TxnStore {
        TxnStore::new(dir.path().join("update.json"))
    }

    impl FakeService {
        fn new(state: AgentState, plist: PathBuf) -> Self {
            Self {
                state: Mutex::new(state),
                pid: Mutex::new(None),
                plist,
                trace: Mutex::new(Vec::new()),
                fail_bootout: false,
                fail_print_after_bootout: false,
                failed_enables: Mutex::new(0),
                last_exit: Mutex::new(0),
                program: Mutex::new(None),
                disabled: Mutex::new(false),
                outstanding: Mutex::new(false),
                intent_on_bootout: None,
                outstanding_after_bootstrap: false,
                swap_on_enable: Mutex::new(None),
                crash_after_bootstrap: false,
                fail_bootstrap: false,
                timeout_bootstrap: false,
                vanish_after_print: Mutex::new(false),
                vanish_at: Mutex::new(None),
                timeout_bootout: false,
            }
        }
    }

    impl ServiceManager for FakeService {
        fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
            assert_eq!(label, AGENT_LABEL);
            if self.fail_print_after_bootout && self.trace.lock().unwrap().contains(&"bootout") {
                return Err(GuiError::new(
                    Code::Unknown,
                    "launchctl print failed",
                    json!({"reason": "launchctl_failed"}),
                ));
            }
            let state = *self.state.lock().unwrap();
            if std::mem::take(&mut *self.vanish_after_print.lock().unwrap()) {
                *self.state.lock().unwrap() = AgentState::Installed;
            }
            match state {
                AgentState::Loaded => {
                    let pid = match *self.pid.lock().unwrap() {
                        Some(pid) => format!("\n\tpid = {pid}"),
                        None => format!(
                            "\n\tstate = not running\n\tlast exit code = {}",
                            *self.last_exit.lock().unwrap()
                        ),
                    };
                    let program = match &*self.program.lock().unwrap() {
                        Some(program) => format!("\n\tprogram = {}", program.display()),
                        None => String::new(),
                    };
                    Ok(Some(format!(
                        "gui/501/{AGENT_LABEL} = {{\n\tpath = {}{program}{pid}\n}}",
                        self.plist.display()
                    )))
                }
                _ => Ok(None),
            }
        }
        fn kickstart(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("kickstart");
            *self.pid.lock().unwrap() = Some(4242);
            Ok(())
        }
        fn test_point(&self, point: &'static str) {
            let mut at = self.vanish_at.lock().unwrap();
            if *at == Some(point) {
                *at = None;
                *self.state.lock().unwrap() = AgentState::Installed;
            }
        }
        fn print_disabled(&self, _: &str) -> Result<bool, GuiError> {
            Ok(*self.disabled.lock().unwrap())
        }
        fn mutation_outstanding(&self, _: &str) -> Result<bool, GuiError> {
            Ok(*self.outstanding.lock().unwrap())
        }
        fn disable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("disable");
            *self.disabled.lock().unwrap() = true;
            Ok(())
        }
        fn bootout(&self, _: &str) -> Result<(), GuiError> {
            panic!("re-register must not call an unbound bootout")
        }
        fn bootout_targeted(&self, _: &str, target: BootoutTarget) -> Result<(), GuiError> {
            assert!(matches!(target, BootoutTarget::Stopped));
            if self.fail_bootout {
                self.trace.lock().unwrap().push("bootout");
                return Err(GuiError::new(
                    Code::Busy,
                    "the job's process changed before bootout",
                    json!({"reason": "bootout_target_changed"}),
                ));
            }
            self.trace.lock().unwrap().push("bootout");
            *self.state.lock().unwrap() = AgentState::Installed;
            if self.timeout_bootout {
                let mut error =
                    GuiError::launchctl_failed("bootout", None, "no answer within 30 s");
                error.detail["dispatched"] = json!(true);
                return Err(error);
            }
            if let Some(dir) = &self.intent_on_bootout {
                fs::write(dir.join(STOP_INTENT), b"{}").unwrap();
            }
            Ok(())
        }
        /// The production adapter's view: a job launchd no longer has is
        /// reported absent, not unloaded by this call.
        fn bootout_targeted_outcome(
            &self,
            label: &str,
            target: BootoutTarget,
        ) -> Result<crate::service::launchctl::BootoutOutcome, GuiError> {
            use crate::service::launchctl::BootoutOutcome;
            if !matches!(*self.state.lock().unwrap(), AgentState::Loaded) {
                assert!(matches!(target, BootoutTarget::Stopped));
                self.trace.lock().unwrap().push("bootout");
                return Ok(BootoutOutcome::Absent);
            }
            self.bootout_targeted(label, target)
                .map(|()| BootoutOutcome::Unloaded)
        }
        fn enable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("enable");
            if let Some(other) = self.swap_on_enable.lock().unwrap().take() {
                super::write_test_plist(&self.plist, &other);
            }
            let mut failed = self.failed_enables.lock().unwrap();
            if *failed > 0 {
                *failed -= 1;
                return Err(GuiError::new(
                    Code::Unknown,
                    "launchctl enable failed",
                    json!({"reason": "launchctl_failed"}),
                ));
            }
            *self.disabled.lock().unwrap() = false;
            Ok(())
        }
        fn bootstrap(&self, plist: &Path) -> Result<(), GuiError> {
            assert_eq!(plist, self.plist);
            self.trace.lock().unwrap().push("bootstrap");
            if self.timeout_bootstrap {
                let mut error =
                    GuiError::launchctl_failed("bootstrap", None, "no answer within 15 s");
                error.detail["pid"] = json!(4343);
                return Err(error);
            }
            if self.fail_bootstrap {
                return Err(GuiError::launchctl_failed(
                    "bootstrap",
                    Some(5),
                    "Input/output error",
                ));
            }
            *self.state.lock().unwrap() = AgentState::Loaded;
            if self.outstanding_after_bootstrap {
                *self.outstanding.lock().unwrap() = true;
            }
            if self.crash_after_bootstrap {
                panic!("the app dies right after its bootstrap landed");
            }
            Ok(())
        }
    }

    #[test]
    fn a_loaded_stale_job_is_booted_out_before_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        reregister_down_daemon(&service, &plist, &store(&dir), dir.path()).unwrap();
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
    }

    #[test]
    fn a_loaded_job_with_a_pid_is_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        *service.pid.lock().unwrap() = Some(41);
        let error = reregister_down_daemon(&service, &plist, &store(&dir), dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("daemon_still_running"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[test]
    fn a_disabled_loaded_label_is_refused_before_any_change() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Loaded, plist.clone());
        *service.disabled.lock().unwrap() = true;
        service.fail_bootout = true;
        let error = reregister_down_daemon(&service, &plist, &store(&dir), dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("agent_disabled"));
        assert!(service.trace.lock().unwrap().is_empty(), "nothing changed");
        assert!(*service.disabled.lock().unwrap(), "still disabled");
        assert_eq!(reregister_journal::pending(&store(&dir)).unwrap(), None);
    }

    #[test]
    fn a_failed_bootout_re_enables_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Loaded, plist.clone());
        service.fail_bootout = true;
        let error = reregister_down_daemon(&service, &plist, &store(&dir), dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("bootout_target_changed"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "enable"]
        );
        // The label is enabled again, so the record is closed.
        assert_eq!(reregister_journal::pending(&store(&dir)).unwrap(), None);
    }

    #[test]
    fn a_print_failure_after_bootout_re_enables_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Loaded, plist.clone());
        service.fail_print_after_bootout = true;
        let error = reregister_down_daemon(&service, &plist, &store(&dir), dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable"]
        );
    }

    #[test]
    fn a_failed_enable_after_bootout_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        *service.failed_enables.lock().unwrap() = 1;
        let error = reregister_down_daemon(&service, &plist, &store(&dir), dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "enable"]
        );
    }

    #[test]
    fn an_unloaded_job_is_bootstrapped() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        let journal = store(&dir);
        reregister_down_daemon(&service, &plist, &journal, dir.path()).unwrap();
        // Codex r3 #3: no redundant enable, and the record closed once no
        // mutation was outstanding.
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    #[test]
    fn an_unloaded_job_behind_a_disabled_label_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        *service.disabled.lock().unwrap() = true;
        let journal = store(&dir);
        let error = reregister_down_daemon(&service, &plist, &journal, dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("agent_disabled"));
        assert!(service.trace.lock().unwrap().is_empty());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    // Codex r3 #3: a bootstrap child still running past its deadline keeps
    // the record open, so the next owner waits for it.
    #[test]
    fn a_delayed_bootstrap_child_keeps_the_record_until_it_settles() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Installed, plist.clone());
        service.outstanding_after_bootstrap = true;
        let journal = store(&dir);
        reregister_down_daemon(&service, &plist, &journal, dir.path()).unwrap();
        let record = reregister_journal::pending(&journal).unwrap().unwrap();
        assert_eq!(record["phase"], json!("bootstrapping"));
        // Slice 1b: the child outlived the settle wait, so the gate was let
        // go with the in-flight marker that `daemon stop` waits out, and no
        // further launch is dispatched while the child can still land.
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(gate.inflight_live());
        let error = launch_under(&gate, &service, || -> Result<(), GuiError> {
            panic!("dispatched while a launch child was outstanding")
        })
        .unwrap_err();
        assert_eq!(error.reason(), Some("launch_in_flight"));
        assert!(crate::service::pre_dispatch_error(&error));
        drop(gate);
        assert_eq!(
            journal.require_idle().unwrap_err().reason(),
            Some("reregister_pending")
        );
        assert_eq!(
            reregister_journal::reconcile(&journal, &service)
                .unwrap_err()
                .reason(),
            Some("reregister_pending")
        );
        *service.outstanding.lock().unwrap() = false;
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
        // Once the child exited, the next launch clears the marker and
        // settles normally.
        gated_launch(dir.path(), &service, || Ok(())).unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(!gate.inflight_live());
    }

    // Slice 1b: a launch keeps the gate until its launchctl child exited.
    #[test]
    fn a_launch_keeps_the_gate_until_its_child_settles() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = std::sync::Arc::new(FakeService::new(AgentState::Installed, plist.clone()));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let (service, dir) = (service.clone(), dir.path().to_path_buf());
            std::thread::spawn(move || {
                let gate = LaunchGate::acquire(&dir, Duration::ZERO).unwrap();
                launch_settling(&gate, service.as_ref(), Duration::from_secs(30), || {
                    // The child is still running when bootstrap returns.
                    *service.outstanding.lock().unwrap() = true;
                    tx.send(()).unwrap();
                    Ok(())
                })
            })
        };
        rx.recv().unwrap();
        // A CLI stop now cannot take the gate.
        assert!(LaunchGate::acquire(dir.path(), Duration::from_millis(30)).is_err());
        *service.outstanding.lock().unwrap() = false;
        worker.join().unwrap().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(!gate.inflight_live(), "settled in time: no marker");
    }

    // Codex l2r1 #2: the gate is held for at most `hold` in all, dispatch
    // included, so a CLI stop waiting on it is never outlasted by settling.
    #[test]
    fn a_launch_lets_go_of_the_gate_within_its_hold() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        let service = FakeService::new(AgentState::Installed, plist);
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        let began = Instant::now();
        launch_settling(&gate, &service, Duration::from_secs(1), || {
            // A slow child that is still running when its call returns.
            std::thread::sleep(Duration::from_millis(800));
            *service.outstanding.lock().unwrap() = true;
            Ok(())
        })
        .unwrap();
        let held = began.elapsed();
        assert!(
            held < Duration::from_millis(1_400),
            "held the gate {held:?}"
        );
        assert!(
            gate.inflight_live(),
            "unsettled: the marker covers the rest"
        );
    }

    // Codex l2r1 #1: no dispatch without its in-flight marker; a marker that
    // cannot be written is a refusal before any launchctl child.
    #[test]
    fn a_launch_whose_marker_cannot_be_written_is_not_dispatched() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        let service = FakeService::new(AgentState::Installed, plist);
        fs::create_dir_all(
            dir.path()
                .join(strata_client::launch_gate::INFLIGHT)
                .join("blocker"),
        )
        .unwrap();
        let error = gated_launch(dir.path(), &service, || -> Result<(), GuiError> {
            panic!("dispatched without its in-flight marker")
        })
        .unwrap_err();
        assert_eq!(error.reason(), Some("launch_marker_unwritable"));
        assert!(crate::service::pre_dispatch_error(&error));
    }

    // Codex r3 #1: a CLI stop that completes while the app has the job
    // unloaded wins: no bootstrap, label enabled again, job stays down.
    #[test]
    fn a_cli_stop_during_the_unloaded_interval_is_not_reversed() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Loaded, plist.clone());
        service.intent_on_bootout = Some(dir.path().to_path_buf());
        let journal = store(&dir);
        let error = reregister_down_daemon(&service, &plist, &journal, dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("cli_stopped"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable"]
        );
        assert!(!*service.disabled.lock().unwrap());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    // Codex r3 #1: while a CLI start/stop holds the gate the app dispatches
    // nothing; it reports Busy and the next pass decides again.
    #[test]
    fn no_launch_is_dispatched_while_the_cli_holds_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        let held = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        let journal = store(&dir);
        let error = reregister_down_daemon(&service, &plist, &journal, dir.path()).unwrap_err();
        assert_eq!(error.reason(), Some("launch_in_flight"));
        assert!(service.trace.lock().unwrap().is_empty());
        drop(held);
        // An unreadable intent counts as a stop, never as "no stop".
        fs::create_dir(dir.path().join(STOP_INTENT)).unwrap();
        assert!(stop_intended(dir.path()));
        let error = gated_launch(dir.path(), &service, || Ok(())).unwrap_err();
        assert_eq!(error.reason(), Some("cli_stopped"));
    }

    /// A home with a plist that runs `<home>/git-stratad` (returned as the
    /// bundled program), a socket path nobody serves (the daemon is down)
    /// and, when given, the daemon's last shutdown mode.
    struct Down {
        _dir: tempfile::TempDir,
        home: PathBuf,
        socket: PathBuf,
        program: PathBuf,
    }

    fn write_plist(plist: &Path, program: &Path) {
        super::write_test_plist(plist, program);
    }

    fn down_home(mode: Option<&str>) -> Down {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let program = home.join("git-stratad");
        fs::write(&program, b"daemon").unwrap();
        let plist = plist_for_home(&home);
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        write_plist(&plist, &program);
        let config = home.join("cfg");
        fs::create_dir_all(&config).unwrap();
        if let Some(mode) = mode {
            fs::write(
                config.join("last_shutdown.json"),
                format!(r#"{{"mode":"{mode}"}}"#),
            )
            .unwrap();
        }
        Down {
            _dir: dir,
            socket: config.join("d.sock"),
            home,
            program,
        }
    }

    impl Down {
        fn service(&self, state: AgentState) -> FakeService {
            let service = FakeService::new(state, plist_for_home(&self.home));
            *service.program.lock().unwrap() = Some(self.program.clone());
            service
        }
        fn recover(&self, service: &FakeService) -> Result<Supervise, GuiError> {
            recover_sync(
                &self.home,
                &self.socket,
                service,
                bundle(),
                &self.program,
                Duration::ZERO,
            )
        }
    }

    #[test]
    fn recover_kickstarts_the_same_build_and_reregisters_a_changed_one() {
        let d = down_home(Some("stop"));
        write_stamp(&d.home, &bundle()).unwrap();
        let service = d.service(AgentState::Loaded);
        assert_eq!(d.recover(&service).unwrap(), Supervise::Kickstart);
        assert_eq!(*service.trace.lock().unwrap(), ["kickstart"]);

        let d = down_home(Some("stop"));
        write_stamp(&d.home, &old()).unwrap();
        let service = d.service(AgentState::Loaded);
        assert_eq!(d.recover(&service).unwrap(), Supervise::Reregister);
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
        // The re-register dropped the old stamp before dispatch, and nobody
        // served afterwards, so nothing is recorded.
        assert_eq!(read_stamp(&d.home), None);
    }

    /// Codex l3r1 #3: the supervisor saw the job loaded with no process; a
    /// frozen CLI booted it out before the re-register's own read. That is
    /// a stop: nothing is bootstrapped, in this pass or the next.
    #[test]
    fn recover_never_bootstraps_a_job_booted_out_after_it_was_seen_loaded() {
        let d = down_home(Some("hold"));
        write_stamp(&d.home, &old()).unwrap();
        let service = d.service(AgentState::Loaded);
        *service.vanish_after_print.lock().unwrap() = true;
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    fn no_launch(service: &FakeService) {
        let trace = service.trace.lock().unwrap().clone();
        assert!(
            !trace.contains(&"bootstrap") && !trace.contains(&"kickstart"),
            "{trace:?}"
        );
    }

    /// Codex l3r2 #1: the pass saw the app's own job loaded with no
    /// process; a frozen CLI booted it out while the pass journaled its
    /// re-register (stale stamp) or checked the job it would kickstart
    /// (matching stamp: the disappearance lands before that check's read).
    /// After any earlier shutdown mode, that is a stop: nothing is launched
    /// in this pass or the next.
    #[test]
    fn a_job_booted_out_mid_pass_stays_stopped_with_a_matching_or_stale_stamp() {
        for mode in [Some("hold"), Some("stop"), Some("restart"), None] {
            for (stamp, at) in [
                (old(), "observed"),
                (old(), "reregister_journaled"),
                (bundle(), "observed"),
            ] {
                let case = format!("{mode:?} {} {at}", stamp.version);
                let d = down_home(mode);
                write_stamp(&d.home, &stamp).unwrap();
                let service = d.service(AgentState::Loaded);
                if at == "observed" {
                    *service.vanish_after_print.lock().unwrap() = true;
                } else {
                    *service.vanish_at.lock().unwrap() = Some(at);
                }
                assert_eq!(
                    d.recover(&service).ok(),
                    Some(Supervise::StayStopped),
                    "{case}"
                );
                no_launch(&service);
                assert_eq!(
                    d.recover(&service).ok(),
                    Some(Supervise::StayStopped),
                    "{case}"
                );
                no_launch(&service);
                assert!(!*service.disabled.lock().unwrap(), "{case}");
            }
        }
    }

    /// Codex l3r3 #2: the re-register's own bootout unloads the job and its
    /// child then times out. The job gone after that dispatched bootout was
    /// unloaded by the app, not by a CLI stop: the pass re-registers it
    /// (one bootstrap) and records no stop, so the next pass does not leave
    /// it down.
    #[test]
    fn the_reregisters_own_timed_out_bootout_is_not_a_stop() {
        let d = down_home(Some("hold"));
        write_stamp(&d.home, &old()).unwrap();
        let mut service = d.service(AgentState::Loaded);
        service.timeout_bootout = true;
        let first = d.recover(&service);
        assert_eq!(
            first.as_ref().ok(),
            Some(&Supervise::Reregister),
            "{first:?}"
        );
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "enable", "bootstrap"]
        );
        assert!(!*service.disabled.lock().unwrap());
        // Nobody served; the next pass starts the loaded job again rather
        // than keeping a stop nobody asked for.
        let next = d.recover(&service);
        assert_ne!(
            next.as_ref().ok(),
            Some(&Supervise::StayStopped),
            "{next:?}"
        );
    }

    /// Codex l3r2 regression: a foreign same-label job, seen loaded and then
    /// removed (the documented repair), is not a stop of the app's job: the
    /// next pass starts the owned plist. (A foreign job is refused at the
    /// first read, before any journal write.)
    #[test]
    fn removing_a_foreign_job_mid_pass_lets_the_next_pass_start_the_owned_plist() {
        for mode in [Some("hold"), Some("stop"), Some("restart"), None] {
            for stamp in [old(), bundle()] {
                let case = format!("{mode:?} {}", stamp.version);
                let d = down_home(mode);
                write_stamp(&d.home, &stamp).unwrap();
                let foreign = d.home.join("Elsewhere/com.gwd.git-stratad.plist");
                fs::create_dir_all(foreign.parent().unwrap()).unwrap();
                write_plist(&foreign, &d.program);
                let mut service = d.service(AgentState::Loaded);
                service.plist = foreign;
                *service.vanish_after_print.lock().unwrap() = true;
                let error = d.recover(&service).unwrap_err();
                assert_eq!(error.reason(), Some("agent_plist_mismatch"), "{case}");
                assert!(service.trace.lock().unwrap().is_empty(), "{case}");
                service.plist = plist_for_home(&d.home);
                assert_eq!(
                    d.recover(&service).ok(),
                    Some(Supervise::Reregister),
                    "{case}"
                );
                let trace = service.trace.lock().unwrap().clone();
                assert_eq!(trace, ["bootstrap"], "{case}");
            }
        }
    }

    #[test]
    fn recover_keeps_a_cli_stop_stopped_and_leaves_a_crash_to_launchd() {
        let d = down_home(Some("sigterm"));
        write_stamp(&d.home, &bundle()).unwrap();
        let service = d.service(AgentState::Installed);
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());

        // Unloaded after an app flow (not a SIGTERM): bootstrap it again.
        let d = down_home(Some("hold"));
        write_stamp(&d.home, &bundle()).unwrap();
        let service = d.service(AgentState::Installed);
        assert_eq!(d.recover(&service).unwrap(), Supervise::Reregister);
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);

        let d = down_home(None);
        write_stamp(&d.home, &bundle()).unwrap();
        let service = d.service(AgentState::Loaded);
        *service.last_exit.lock().unwrap() = 1;
        assert_eq!(d.recover(&service).unwrap(), Supervise::Leave);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[test]
    fn recover_never_starts_a_job_or_plist_that_runs_another_daemon() {
        // Loaded, same build, but the job runs a different binary.
        let d = down_home(Some("stop"));
        write_stamp(&d.home, &bundle()).unwrap();
        let service = d.service(AgentState::Loaded);
        let other = d.home.join("other-stratad");
        fs::write(&other, b"other").unwrap();
        *service.program.lock().unwrap() = Some(other.clone());
        let error = d.recover(&service).unwrap_err();
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert!(service.trace.lock().unwrap().is_empty());

        // Unloaded, and the plist points at another daemon.
        let d = down_home(Some("stop"));
        write_plist(&plist_for_home(&d.home), &other);
        let service = d.service(AgentState::Installed);
        let error = d.recover(&service).unwrap_err();
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert!(service.trace.lock().unwrap().is_empty());

        // An unreadable plist proves nothing either.
        let d = down_home(Some("stop"));
        fs::write(plist_for_home(&d.home), b"not a plist").unwrap();
        let service = d.service(AgentState::Installed);
        assert_eq!(
            d.recover(&service).unwrap_err().reason(),
            Some("agent_program_mismatch")
        );
        assert!(service.trace.lock().unwrap().is_empty());
    }

    fn running(version: &str, cdhash: &str) -> serde_json::Value {
        json!({"version": version, "cdhash": cdhash, "pid": 777,
               "features": ["daemon.cdhash", CDHASH_RUNNING_FEATURE]})
    }

    #[test]
    fn only_a_daemon_serving_the_bundled_build_is_recorded() {
        let b = bundle();
        // Codex r2 #6: a hashless peer is usable but unconfirmed.
        assert!(!serving_matches(&json!({"version": "0.3.6"}), &b));
        assert!(serving_matches(&running("0.3.6", "1A554A3D"), &b));
        assert!(!serving_matches(&running("0.3.6", "bf3cf246"), &b));
        assert!(!serving_matches(&json!({"version": "0.3.5"}), &b));
        assert!(!serving_matches(&json!({}), &b));
        let unsigned = RegistrationStamp::from_bundle("0.3.6", None);
        assert!(!serving_matches(&running("0.3.6", "1a554a3d"), &unsigned));
    }

    #[test]
    fn a_pathname_hash_daemon_is_never_recorded_as_the_bundle() {
        // 0.3.6: `daemon.cdhash` only; its hash is the file's, not the
        // process's, even when it happens to equal the bundle's.
        let b = bundle();
        let pathname = json!({"version": "0.3.6", "cdhash": "1a554a3d",
                              "features": ["daemon.cdhash"]});
        assert_eq!(serving_verdict(&pathname, &b), Serving::Unconfirmed);
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &b).unwrap();
        apply_evidence(dir.path(), Some(&pathname), &b, Some(777));
        assert_eq!(read_stamp(dir.path()), None, "a positive stamp is dropped");
        apply_evidence(
            dir.path(),
            Some(&running("0.3.6", "1a554a3d")),
            &b,
            Some(777),
        );
        assert_eq!(read_stamp(dir.path()), Some(b));
    }

    #[test]
    fn a_different_version_is_a_mismatch_without_any_hash() {
        let b = bundle();
        assert_eq!(
            serving_verdict(&json!({"version": "0.3.5"}), &b),
            Serving::Mismatch
        );
        assert_eq!(
            serving_verdict(&running("0.3.6", "bf3cf246"), &b),
            Serving::Mismatch
        );
        assert_eq!(serving_verdict(&json!({}), &b), Serving::Unconfirmed);
        let mut no_hash = running("0.3.6", "x");
        no_hash["cdhash"] = serde_json::Value::Null;
        assert_eq!(serving_verdict(&no_hash, &b), Serving::Unconfirmed);
    }

    // Codex l2r1 #6: v0.3.6 wrote an unversioned stamp, also after a
    // version-only reply. It is never read as evidence; ours carries the
    // format.
    #[test]
    fn an_unversioned_0_3_6_stamp_is_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = stamp_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"version":"0.3.6","cdhash":"1a554a3d"}"#).unwrap();
        assert_eq!(read_stamp(dir.path()), None);
        write_stamp(dir.path(), &bundle()).unwrap();
        assert_eq!(read_stamp(dir.path()), Some(bundle()));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"format\""), "{text}");
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    // Codex l2r1 #6: a stamp that cannot be unlinked (its directory is not
    // writable) is still invalidated: emptied, so it never reads again.
    #[test]
    fn a_stamp_that_cannot_be_unlinked_is_emptied() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        set_mode(&parent, 0o555);
        forget_stamp(dir.path());
        let after_forget = read_stamp(dir.path());
        write_stamp(dir.path(), &bundle()).unwrap_err();
        drop_stamp_before(
            &crate::update::cache::path(dir.path()),
            RegistrationChange::Reregister,
        );
        let after_drop = read_stamp(dir.path());
        set_mode(&parent, 0o755);
        assert_eq!(after_forget, None);
        assert_eq!(after_drop, None);
    }

    // Codex l2r1 #6: neither unlinked nor emptied (the file is read-only
    // too): this process never reads it as evidence again until a write
    // succeeds.
    #[test]
    fn a_stamp_that_cannot_be_invalidated_is_never_read_again() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        set_mode(&path, 0o444);
        set_mode(&parent, 0o555);
        forget_stamp(dir.path());
        let after_forget = read_stamp(dir.path());
        set_mode(&parent, 0o755);
        set_mode(&path, 0o644);
        assert_eq!(after_forget, None);
        assert_eq!(read_stamp(dir.path()), None, "still not trusted");
        write_stamp(dir.path(), &bundle()).unwrap();
        assert_eq!(read_stamp(dir.path()), Some(bundle()));
    }

    /// Codex l2r1 cleanup: the distrust outlives the app. After a relaunch
    /// (the in-memory set is empty), the same un-invalidatable stamp is
    /// still not evidence; a later successful write is.
    #[test]
    fn an_uninvalidatable_stamp_stays_untrusted_after_an_app_restart() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        set_mode(&path, 0o444);
        set_mode(&parent, 0o555);
        forget_stamp(dir.path());
        set_mode(&parent, 0o755);
        set_mode(&path, 0o644);
        // A relaunched app: nothing in memory.
        untrusted().remove(&path);
        assert_eq!(read_stamp(dir.path()), None, "still not trusted");
        write_stamp(dir.path(), &bundle()).unwrap();
        assert_eq!(read_stamp(dir.path()), Some(bundle()));
    }

    /// Codex l2r2 #1: a stamp path that is a symlink, in a directory that
    /// refuses the unlink, is never emptied through the link.
    #[test]
    fn invalidating_a_symlinked_stamp_leaves_its_target_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&parent).unwrap();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "precious\n").unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        set_mode(&parent, 0o555);
        forget_stamp(dir.path());
        let after = read_stamp(dir.path());
        set_mode(&parent, 0o755);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious\n");
        assert_eq!(
            fs::metadata(&victim).unwrap().permissions().mode() & 0o7777,
            0o644
        );
        assert_eq!(after, None);
    }

    /// Codex l2r2 #1: a stamp with a second hard link is neither emptied
    /// nor chmodded in place (that would change the other name too), and
    /// is never read as evidence.
    #[test]
    fn invalidating_a_hard_linked_stamp_leaves_the_other_name_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        let other = dir.path().join("other.json");
        fs::hard_link(&path, &other).unwrap();
        let bytes = fs::read(&other).unwrap();
        let mode = fs::metadata(&other).unwrap().permissions().mode();
        assert_eq!(
            read_stamp(dir.path()),
            None,
            "a linked stamp is no evidence"
        );
        set_mode(&parent, 0o555);
        forget_stamp(dir.path());
        set_mode(&parent, 0o755);
        assert_eq!(fs::read(&other).unwrap(), bytes);
        assert_eq!(fs::metadata(&other).unwrap().permissions().mode(), mode);
    }

    /// Codex l2r2 #1: the distrust marker is replaced, never written
    /// through a symlink at its path.
    #[test]
    fn the_distrust_marker_never_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "precious\n").unwrap();
        let marker = untrusted_marker(&path).unwrap();
        std::os::unix::fs::symlink(&victim, &marker).unwrap();
        set_mode(&path, 0o444);
        set_mode(&parent, 0o555);
        forget_stamp(dir.path());
        set_mode(&parent, 0o755);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious\n");
        assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_file());
        untrusted().remove(&path);
        assert_eq!(read_stamp(dir.path()), None);
    }

    /// Codex l2r2 #1: fail safe. Unlink, replace, truncation and the
    /// marker all refused (neither the stamp's directory nor the one above
    /// it is writable, the stamp is read-only): a relaunched app still
    /// does not trust the stamp.
    #[test]
    fn a_stamp_no_invalidation_could_reach_stays_untrusted_after_a_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        let path = stamp_path(dir.path());
        let parent = path.parent().unwrap().to_path_buf();
        let grand = parent.parent().unwrap().to_path_buf();
        set_mode(&path, 0o444);
        set_mode(&parent, 0o555);
        set_mode(&grand, 0o555);
        forget_stamp(dir.path());
        untrusted().remove(&path);
        let after_relaunch = read_stamp(dir.path());
        set_mode(&grand, 0o755);
        set_mode(&parent, 0o755);
        assert_eq!(after_relaunch, None, "still not trusted");
        write_stamp(dir.path(), &bundle()).unwrap();
        assert_eq!(read_stamp(dir.path()), Some(bundle()));
    }

    #[test]
    fn a_silent_daemon_is_no_evidence() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        apply_evidence(dir.path(), None, &bundle(), None);
        assert_eq!(read_stamp(dir.path()), Some(bundle()));
    }

    /// Answers `daemon_status` with `status` on `socket` until dropped.
    struct Answering {
        done: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Answering {
        fn new(socket: &Path, status: serde_json::Value) -> Answering {
            use std::io::{BufRead, BufReader, Write};
            use std::sync::atomic::Ordering;
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = done.clone();
            let thread = std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            let mut line = String::new();
                            let mut reader = BufReader::new(&stream);
                            // A busy machine may interrupt the read; retry
                            // instead of dropping the client unanswered.
                            let read = loop {
                                match reader.read_line(&mut line) {
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            std::io::ErrorKind::Interrupted
                                                | std::io::ErrorKind::WouldBlock
                                        ) =>
                                    {
                                        std::thread::sleep(Duration::from_millis(1));
                                    }
                                    other => break other,
                                }
                            };
                            if let Err(e) = read {
                                eprintln!("Answering: read failed: {e:?}");
                                continue;
                            }
                            let request: serde_json::Value =
                                serde_json::from_str(&line).unwrap_or_default();
                            let reply = json!({"ok": true, "data": status, "error": null,
                                               "id": request["id"]});
                            let _ = writeln!(&stream, "{reply}");
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(2)),
                    }
                }
            });
            Answering {
                done,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Answering {
        fn drop(&mut self) {
            self.done.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = self.thread.take().map(std::thread::JoinHandle::join);
        }
    }

    #[test]
    fn the_supervisor_forgets_a_positive_stamp_when_the_serving_daemon_does_not_prove_the_bundle() {
        for status in [
            json!({"version": "0.3.6", "cdhash": "1a554a3d", "features": ["daemon.cdhash"]}),
            running("0.3.6", "bf3cf246"),
            json!({"version": "0.3.5"}),
        ] {
            let d = down_home(None);
            write_stamp(&d.home, &bundle()).unwrap();
            let _daemon = Answering::new(&d.socket, status.clone());
            let service = d.service(AgentState::Loaded);
            assert_eq!(d.recover(&service).unwrap(), Supervise::Leave);
            assert_eq!(read_stamp(&d.home), None, "{status}");
            assert!(service.trace.lock().unwrap().is_empty());
        }
        let d = down_home(None);
        let _daemon = Answering::new(&d.socket, running("0.3.6", "1a554a3d"));
        let service = d.service(AgentState::Loaded);
        *service.pid.lock().unwrap() = Some(777);
        assert_eq!(d.recover(&service).unwrap(), Supervise::Leave);
        assert_eq!(read_stamp(&d.home), Some(bundle()));
    }

    // Codex l2r1 #6: a socket responder proves the bundle only as the job
    // launchd owns: a separately started daemon (another PID, or a job with
    // no process) never vouches for the registration.
    #[test]
    fn only_the_launchd_owned_pid_can_vouch_for_the_registration() {
        let mut status = running("0.3.6", "1a554a3d");
        status["pid"] = json!(777);
        for owned in [None, Some(4242)] {
            let d = down_home(None);
            write_stamp(&d.home, &bundle()).unwrap();
            let _daemon = Answering::new(&d.socket, status.clone());
            let service = d.service(AgentState::Loaded);
            *service.pid.lock().unwrap() = owned;
            assert_eq!(d.recover(&service).unwrap(), Supervise::Leave);
            assert_eq!(read_stamp(&d.home), None, "{owned:?}");
        }
        let d = down_home(None);
        let _daemon = Answering::new(&d.socket, status);
        let service = d.service(AgentState::Loaded);
        *service.pid.lock().unwrap() = Some(777);
        assert_eq!(d.recover(&service).unwrap(), Supervise::Leave);
        assert_eq!(read_stamp(&d.home), Some(bundle()));
    }

    // Codex l2r2 #6: the PID vouches only from a dump of this home's
    // registration: launchd's job must name this login's plist and run the
    // expected program. A foreign same-label job (another plist, or one
    // running another copy of the build) never writes a positive stamp.
    #[test]
    fn a_foreign_registration_never_vouches_for_the_stamp() {
        let mut status = running("0.3.6", "1a554a3d");
        status["pid"] = json!(777);
        let d = down_home(None);
        let other = d.home.join("copy-of-stratad");
        fs::write(&other, b"daemon").unwrap();
        let foreign_plist = d.home.join("Elsewhere/com.gwd.git-stratad.plist");
        // (plist, program) per case: a foreign plist, a foreign program, no
        // program line at all.
        let cases: [(PathBuf, Option<PathBuf>); 3] = [
            (foreign_plist, Some(d.program.clone())),
            (plist_for_home(&d.home), Some(other)),
            (plist_for_home(&d.home), None),
        ];
        for (plist, program) in cases {
            write_stamp(&d.home, &bundle()).unwrap();
            let _daemon = Answering::new(&d.socket, status.clone());
            let service = FakeService::new(AgentState::Loaded, plist.clone());
            *service.program.lock().unwrap() = program.clone();
            *service.pid.lock().unwrap() = Some(777);
            assert_eq!(d.recover(&service).unwrap(), Supervise::Leave);
            assert_eq!(read_stamp(&d.home), None, "{plist:?} {program:?}");
            drop(_daemon);
            let _ = fs::remove_file(&d.socket);
        }
    }

    #[test]
    fn a_recorded_cli_stop_holds_in_every_job_state() {
        for job in [
            Job::Unloaded,
            Job::Stopped { failed: false },
            Job::Stopped { failed: true },
        ] {
            for same_build in [true, false] {
                let o = Observed {
                    stop_intent: true,
                    app_unloaded: true,
                    ..observed(job, Some("restart"), same_build)
                };
                assert_eq!(supervise(&o), Supervise::StayStopped, "{job:?}");
            }
        }
    }

    #[test]
    fn an_older_sigterm_does_not_hold_after_the_apps_own_unload() {
        let o = Observed {
            app_unloaded: true,
            ..observed(Job::Unloaded, Some("sigterm"), true)
        };
        assert_eq!(supervise(&o), Supervise::Reregister);
        assert_eq!(
            supervise(&observed(Job::Unloaded, Some("sigterm"), true)),
            Supervise::StayStopped
        );
    }

    #[test]
    fn recover_keeps_a_recorded_cli_stop_stopped() {
        let d = down_home(Some("hold"));
        write_stamp(&d.home, &bundle()).unwrap();
        fs::write(d.socket.parent().unwrap().join(STOP_INTENT), b"{}").unwrap();
        let service = d.service(AgentState::Installed);
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    fn shutdown(d: &Down, epoch: &str) {
        fs::write(
            d.socket.parent().unwrap().join("last_shutdown.json"),
            format!(r#"{{"mode":"sigterm","epoch":"{epoch}"}}"#),
        )
        .unwrap();
    }

    // Codex r3 #2: the app's unload evidence outlives the re-register record.
    // A crash right after its clear still lets an older SIGTERM restart.
    #[test]
    fn the_apps_unload_survives_a_crash_after_the_record_was_cleared() {
        let d = down_home(None);
        write_stamp(&d.home, &bundle()).unwrap();
        shutdown(&d, "e1");
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap();
        let plist = plist_for_home(&d.home);
        reregister_journal::begin_known(&journal, true, &plist, config).unwrap();
        reregister_journal::advance_unloaded(&journal, config).unwrap();
        reregister_journal::clear(&journal).unwrap();
        // crash here: nothing in this process remembers the unload.
        let service = d.service(AgentState::Installed);
        assert_eq!(d.recover(&service).unwrap(), Supervise::Reregister);
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);
    }

    // Slice 1b: a 0.3.4/0.3.5 CLI boots out the job the app just loaded
    // before the daemon ran (no new shutdown record). The evidence matches
    // the epoch, but the app's bootstrap had landed, so it stays down.
    #[test]
    fn a_frozen_cli_bootout_of_the_apps_freshly_loaded_job_holds() {
        let d = down_home(None);
        write_stamp(&d.home, &bundle()).unwrap();
        shutdown(&d, "e1");
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap();
        let service = d.service(AgentState::Loaded);
        reregister_down_daemon(&service, &plist_for_home(&d.home), &journal, config).unwrap();
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
        // The old CLI's bootout: unloaded, last_shutdown still e1.
        *service.state.lock().unwrap() = AgentState::Installed;
        service.trace.lock().unwrap().clear();
        assert!(!reregister_journal::app_unloaded(&journal, config));
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    // Codex l2r1 #3: the same frozen bootout of the freshly loaded job when
    // the earlier shutdown's mode was `restart`, `hold` or absent (not
    // `sigterm`): the recorded `bootstrapped` evidence alone keeps it down.
    #[test]
    fn a_frozen_bootout_of_the_freshly_loaded_job_holds_after_any_earlier_mode() {
        for mode in [Some("restart"), Some("hold"), None] {
            let d = down_home(None);
            write_stamp(&d.home, &bundle()).unwrap();
            let config = d.socket.parent().unwrap();
            if let Some(mode) = mode {
                fs::write(
                    config.join("last_shutdown.json"),
                    format!(r#"{{"mode":"{mode}","epoch":"e1"}}"#),
                )
                .unwrap();
            }
            let journal = journal(&d.home);
            let service = d.service(AgentState::Loaded);
            reregister_down_daemon(&service, &plist_for_home(&d.home), &journal, config).unwrap();
            *service.state.lock().unwrap() = AgentState::Installed;
            service.trace.lock().unwrap().clear();
            assert!(
                reregister_journal::external_unload(&journal, config),
                "{mode:?}"
            );
            assert_eq!(
                d.recover(&service).unwrap(),
                Supervise::StayStopped,
                "{mode:?}"
            );
            assert!(service.trace.lock().unwrap().is_empty(), "{mode:?}");
            // Start forgets the evidence: the next unloaded read re-registers.
            reregister_journal::forget_unload(&journal).unwrap();
            assert!(!reregister_journal::external_unload(&journal, config));
        }
    }

    // Codex l2r1 #3: a daemon that ran and shut down since the app's
    // bootstrap is not this case (its own record decides).
    #[test]
    fn a_shutdown_after_the_apps_bootstrap_is_not_an_external_unload() {
        let d = down_home(None);
        let config = d.socket.parent().unwrap();
        fs::write(
            config.join("last_shutdown.json"),
            r#"{"mode":"restart","epoch":"e1"}"#,
        )
        .unwrap();
        let journal = journal(&d.home);
        let service = d.service(AgentState::Loaded);
        reregister_down_daemon(&service, &plist_for_home(&d.home), &journal, config).unwrap();
        fs::write(
            config.join("last_shutdown.json"),
            r#"{"mode":"hold","epoch":"e2"}"#,
        )
        .unwrap();
        assert!(!reregister_journal::external_unload(&journal, config));
    }

    fn last_mode(d: &Down, mode: Option<&str>) {
        let path = d.socket.parent().unwrap().join("last_shutdown.json");
        match mode {
            Some(mode) => fs::write(path, format!(r#"{{"mode":"{mode}","epoch":"e1"}}"#)).unwrap(),
            None => {
                let _ = fs::remove_file(path);
            }
        }
    }

    // Codex l2r2 #4: the supervisor's first bootstrap of a job that was not
    // loaded (no unload by the app) records its landing too. A frozen CLI's
    // bootout of that freshly loaded job, before the daemon ran, holds
    // whatever the earlier shutdown's mode was.
    #[test]
    fn a_frozen_bootout_after_the_supervisors_first_bootstrap_holds() {
        for mode in [Some("restart"), Some("hold"), None] {
            let d = down_home(None);
            last_mode(&d, mode);
            let service = d.service(AgentState::Installed);
            assert_eq!(d.recover(&service).unwrap(), Supervise::Reregister);
            assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"], "{mode:?}");
            // The old CLI's bootout: unloaded, no new shutdown record.
            *service.state.lock().unwrap() = AgentState::Installed;
            service.trace.lock().unwrap().clear();
            assert_eq!(
                d.recover(&service).unwrap(),
                Supervise::StayStopped,
                "{mode:?}"
            );
            assert!(service.trace.lock().unwrap().is_empty(), "{mode:?}");
        }
    }

    // Codex l2r2 #4 crash point: the app dies right after the first
    // bootstrap landed, before it recorded the outcome. The journal already
    // says a launch was dispatched, so a frozen bootout still holds.
    #[test]
    fn a_crash_right_after_the_first_bootstrap_landed_keeps_a_frozen_bootout_down() {
        for mode in [Some("restart"), None] {
            let d = down_home(None);
            last_mode(&d, mode);
            let mut service = d.service(AgentState::Installed);
            service.crash_after_bootstrap = true;
            let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = d.recover(&service);
            }));
            assert!(crashed.is_err(), "{mode:?}");
            service.crash_after_bootstrap = false;
            *service.state.lock().unwrap() = AgentState::Installed;
            service.trace.lock().unwrap().clear();
            // The relaunched app reconciles the open record first.
            let journal = journal(&d.home);
            assert!(reregister_journal::reconcile(&journal, &service).unwrap());
            assert_eq!(
                d.recover(&service).unwrap(),
                Supervise::StayStopped,
                "{mode:?}"
            );
            assert!(service.trace.lock().unwrap().is_empty(), "{mode:?}");
        }
    }

    // Codex l2r2 #4 crash point, re-register path: the app unloaded the
    // stopped job itself, then died right after its bootstrap landed. Its
    // own unload no longer explains an unloaded job: a frozen bootout holds.
    #[test]
    fn a_crash_right_after_the_reregister_bootstrap_landed_keeps_a_frozen_bootout_down() {
        let d = down_home(None);
        last_mode(&d, Some("sigterm"));
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap().to_path_buf();
        let mut service = d.service(AgentState::Loaded);
        service.crash_after_bootstrap = true;
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = reregister_down_daemon(&service, &plist_for_home(&d.home), &journal, &config);
        }));
        assert!(crashed.is_err());
        service.crash_after_bootstrap = false;
        *service.state.lock().unwrap() = AgentState::Installed;
        service.trace.lock().unwrap().clear();
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        service.trace.lock().unwrap().clear();
        assert!(!reregister_journal::app_unloaded(&journal, &config));
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    // Codex l2r2 #4 crash point: the app dies after journaling the
    // bootstrap and before dispatching it. Nothing can have landed: the
    // supervisor still starts the job.
    #[test]
    fn a_crash_before_the_first_bootstrap_was_dispatched_still_starts() {
        let d = down_home(Some("restart"));
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap().to_path_buf();
        reregister_journal::begin_bootstrap(&journal, &plist_for_home(&d.home), &config).unwrap();
        let service = d.service(AgentState::Installed);
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert!(!reregister_journal::external_unload(&journal, &config));
        assert_eq!(d.recover(&service).unwrap(), Supervise::Reregister);
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);
    }

    // A bootstrap that failed outright (its child exited, nothing loaded)
    // landed nothing: the next pass starts the job again.
    #[test]
    fn a_first_bootstrap_that_failed_outright_is_retried() {
        let d = down_home(Some("restart"));
        let mut service = d.service(AgentState::Installed);
        service.fail_bootstrap = true;
        assert!(d.recover(&service).is_err());
        service.fail_bootstrap = false;
        service.trace.lock().unwrap().clear();
        assert_eq!(d.recover(&service).unwrap(), Supervise::Reregister);
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);
    }

    // A bootstrap whose child outlived its deadline may still land: its
    // outcome is uncertain, so an unloaded job then holds until Start.
    #[test]
    fn a_first_bootstrap_whose_outcome_is_uncertain_holds() {
        let d = down_home(Some("restart"));
        let mut service = d.service(AgentState::Installed);
        service.fail_bootstrap = true;
        *service.outstanding.lock().unwrap() = false;
        // The child is still running when the error returns.
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap().to_path_buf();
        reregister_journal::begin_bootstrap(&journal, &plist_for_home(&d.home), &config).unwrap();
        reregister_journal::mark_dispatched(&journal).unwrap();
        *service.outstanding.lock().unwrap() = true;
        let mut timed_out = GuiError::launchctl_failed("bootstrap", None, "no answer within 15 s");
        timed_out.detail["pid"] = json!(4343);
        reregister_journal::launch_failed(&journal, &service, true, &timed_out);
        *service.outstanding.lock().unwrap() = false;
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        service.fail_bootstrap = false;
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    // Codex l2r3 #2: the first bootstrap's child outlived its deadline,
    // landed late, and a frozen CLI booted the job out before the app
    // classified the error (the child has exited, launchd has no job). The
    // outcome is uncertain, not "not landed": the next pass holds.
    #[test]
    fn a_timed_out_bootstrap_stopped_before_classification_holds() {
        let d = down_home(Some("restart"));
        let mut service = d.service(AgentState::Installed);
        service.timeout_bootstrap = true;
        assert!(d.recover(&service).is_err());
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);
        service.timeout_bootstrap = false;
        service.trace.lock().unwrap().clear();
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    // Codex r3 #2: a 0.3.4/0.3.5 CLI (no intent, no gate) stops the daemon
    // after the app's bootstrap and before its record closed: the new
    // SIGTERM is not the app's, so it holds.
    #[test]
    fn a_frozen_cli_stop_after_the_apps_bootstrap_holds() {
        let d = down_home(None);
        write_stamp(&d.home, &bundle()).unwrap();
        shutdown(&d, "e1");
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap();
        let plist = plist_for_home(&d.home);
        reregister_journal::begin_known(&journal, true, &plist, config).unwrap();
        reregister_journal::advance_unloaded(&journal, config).unwrap();
        // The bootstrapped daemon ran (epoch e2) and the old CLI booted it
        // out; the app crashed before clearing its record.
        shutdown(&d, "e2");
        let service = d.service(AgentState::Installed);
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        // Reconcile only re-enabled the label; nothing loaded the job.
        assert_eq!(*service.trace.lock().unwrap(), ["enable"]);
    }

    // Codex r3 #2: no shutdown identity proves nothing; an unloaded job
    // after a SIGTERM stays stopped until Start.
    #[test]
    fn unload_evidence_without_a_shutdown_identity_does_not_restart() {
        let d = down_home(Some("sigterm"));
        write_stamp(&d.home, &bundle()).unwrap();
        let journal = journal(&d.home);
        let config = d.socket.parent().unwrap();
        reregister_journal::begin_known(&journal, true, &plist_for_home(&d.home), config).unwrap();
        reregister_journal::clear(&journal).unwrap();
        assert!(!reregister_journal::app_unloaded(&journal, config));
        let service = d.service(AgentState::Installed);
        assert_eq!(d.recover(&service).unwrap(), Supervise::StayStopped);
        // Start forgets the evidence.
        shutdown(&d, "e1");
        reregister_journal::begin_known(&journal, true, &plist_for_home(&d.home), config).unwrap();
        assert!(reregister_journal::app_unloaded(&journal, config));
        reregister_journal::forget_unload(&journal).unwrap();
        assert!(!reregister_journal::app_unloaded(&journal, config));
    }

    #[test]
    fn two_missing_hashes_never_prove_the_same_build() {
        let unsigned = RegistrationStamp::from_bundle("0.3.6", None);
        assert!(!unsigned.matches(&unsigned.clone()));
        assert!(bundle().matches(&bundle()));
    }

    #[test]
    fn record_serving_forgets_the_stamp_when_nothing_proves_the_build() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &old()).unwrap();
        let service = FakeService::new(AgentState::Installed, plist_for_home(dir.path()));
        record_serving(
            dir.path(),
            &bundle(),
            &dir.path().join("git-stratad"),
            &service,
        );
        assert_eq!(read_stamp(dir.path()), None);
    }

    // Codex l2r1 #5: the supervisor checks the plist before the re-register
    // and again inside the gated dispatch, after `enable`, right before
    // `bootstrap`: a plist replaced in between is never bootstrapped.
    #[test]
    fn recover_checks_the_program_again_right_before_bootstrap() {
        let d = down_home(Some("stop"));
        let service = d.service(AgentState::Loaded);
        let other = d.home.join("other-stratad");
        fs::write(&other, b"another daemon").unwrap();
        *service.swap_on_enable.lock().unwrap() = Some(other);
        let error = d.recover(&service).unwrap_err();
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        let trace = service.trace.lock().unwrap().clone();
        assert!(!trace.contains(&"bootstrap"), "{trace:?}");
        assert_eq!(trace[..3], ["disable", "bootout", "enable"]);
    }

    #[test]
    fn recover_never_kickstarts_a_job_loaded_from_a_foreign_plist() {
        let d = down_home(Some("stop"));
        write_stamp(&d.home, &bundle()).unwrap();
        let foreign = d.home.join("foreign.plist");
        fs::write(&foreign, b"plist").unwrap();
        let mut service = d.service(AgentState::Loaded);
        service.plist = foreign;
        let error = d.recover(&service).unwrap_err();
        assert_eq!(error.reason(), Some("agent_plist_mismatch"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[test]
    fn the_stamp_write_is_atomic_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        write_stamp(dir.path(), &old()).unwrap();
        write_stamp(dir.path(), &bundle()).unwrap();
        assert_eq!(read_stamp(dir.path()), Some(bundle()));
        let parent = stamp_path(dir.path()).parent().unwrap().to_path_buf();
        let names: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    }

    #[test]
    fn the_reregister_is_journaled_before_disable_and_closed_after_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        // The record exists when `disable` runs.
        let journal = store(&dir);
        struct Spy<'a>(&'a FakeService, &'a TxnStore, Mutex<Option<bool>>);
        impl ServiceManager for Spy<'_> {
            fn print(&self, l: &str) -> Result<Option<String>, GuiError> {
                self.0.print(l)
            }
            fn kickstart(&self, l: &str) -> Result<(), GuiError> {
                self.0.kickstart(l)
            }
            fn print_disabled(&self, l: &str) -> Result<bool, GuiError> {
                self.0.print_disabled(l)
            }
            fn disable(&self, l: &str) -> Result<(), GuiError> {
                *self.2.lock().unwrap() =
                    Some(reregister_journal::pending(self.1).unwrap().is_some());
                self.0.disable(l)
            }
            fn bootout(&self, l: &str) -> Result<(), GuiError> {
                self.0.bootout(l)
            }
            fn bootout_targeted(&self, l: &str, t: BootoutTarget) -> Result<(), GuiError> {
                self.0.bootout_targeted(l, t)
            }
            fn enable(&self, l: &str) -> Result<(), GuiError> {
                self.0.enable(l)
            }
            fn bootstrap(&self, p: &Path) -> Result<(), GuiError> {
                self.0.bootstrap(p)
            }
        }
        let spy = Spy(&service, &journal, Mutex::new(None));
        reregister_down_daemon(&spy, &plist, &journal, dir.path()).unwrap();
        assert_eq!(*spy.2.lock().unwrap(), Some(true));
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    #[test]
    fn an_interrupted_reregister_blocks_idle_until_reconciled() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        // Every enable fails: the record must survive the attempt.
        *service.failed_enables.lock().unwrap() = 10;
        let journal = store(&dir);
        reregister_down_daemon(&service, &plist, &journal, dir.path()).unwrap_err();
        let record = reregister_journal::pending(&journal).unwrap().unwrap();
        assert_eq!(record["was_enabled"], json!(true));
        assert_eq!(record["phase"], json!("booted_out"));
        assert_eq!(
            journal.require_idle().unwrap_err().reason(),
            Some("reregister_pending")
        );
        assert!(*service.disabled.lock().unwrap());

        // Next Start or supervisor pass: enable, bootstrap, close.
        *service.failed_enables.lock().unwrap() = 0;
        service.trace.lock().unwrap().clear();
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        // Reconcile only lifts the fence; loading is the caller's decision
        // (Start loads; the supervisor's table honors a CLI stop).
        assert_eq!(*service.trace.lock().unwrap(), ["enable"]);
        assert!(!*service.disabled.lock().unwrap());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
        journal.require_idle().unwrap();
        // Nothing to do the second time.
        assert!(!reregister_journal::reconcile(&journal, &service).unwrap());
    }

    #[test]
    fn a_disable_that_can_still_land_keeps_the_record_open() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        let journal = store(&dir);
        reregister_journal::begin(&journal, &service, &plist, dir.path()).unwrap();
        service.disable(AGENT_LABEL).unwrap();
        // The disable timed out and is still running.
        *service.outstanding.lock().unwrap() = true;
        reregister_journal::unwind(&journal, &service);
        assert!(reregister_journal::pending(&journal).unwrap().is_some());
        assert_eq!(
            reregister_journal::reconcile(&journal, &service)
                .unwrap_err()
                .reason(),
            Some("reregister_pending")
        );
        assert!(reregister_journal::pending(&journal).unwrap().is_some());
        // It landed late (label disabled again) and exited: reconcile repairs it.
        *service.disabled.lock().unwrap() = true;
        *service.outstanding.lock().unwrap() = false;
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert!(!*service.disabled.lock().unwrap());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    #[test]
    fn a_move_or_install_journal_owns_the_label_over_a_reregister() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        let journal = store(&dir);
        reregister_journal::begin(&journal, &service, &plist, dir.path()).unwrap();
        *service.disabled.lock().unwrap() = true;
        // A Move record written alongside (older build) owns the fence.
        journal
            .edit_document(|doc| {
                doc.insert("move".into(), json!({"phase": "disabled"}));
                Ok(())
            })
            .unwrap();
        service.trace.lock().unwrap().clear();
        assert_eq!(
            reregister_journal::reconcile(&journal, &service)
                .unwrap_err()
                .reason(),
            Some("move_in_progress")
        );
        assert!(service.trace.lock().unwrap().is_empty());
        assert!(*service.disabled.lock().unwrap());
        // And no new re-register opens while an install txn is open.
        let other = tempfile::tempdir().unwrap();
        let journal = store(&other);
        journal
            .edit_document(|doc| {
                doc.insert("txn".into(), json!({"phase": "fenced"}));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            reregister_journal::begin_known(&journal, true, &plist, dir.path())
                .unwrap_err()
                .reason(),
            Some("update_in_progress")
        );
    }

    #[test]
    fn unwind_keeps_a_label_the_user_disabled_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        *service.disabled.lock().unwrap() = true;
        let journal = store(&dir);
        reregister_journal::begin(&journal, &service, &plist, dir.path()).unwrap();
        reregister_journal::unwind(&journal, &service);
        assert!(*service.disabled.lock().unwrap());
        assert!(!service.trace.lock().unwrap().contains(&"enable"));
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    #[test]
    fn a_record_whose_disable_never_ran_closes() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        let journal = store(&dir);
        // Crash between writing the record and dispatching disable.
        reregister_journal::begin(&journal, &service, &plist, dir.path()).unwrap();
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    // Codex l2r1 #4: a bootstrap-only record never disabled the label, so
    // its recovery never enables it: a disable set since (a Move's fence,
    // or the user's) stays. It closes once no label change can land.
    #[test]
    fn a_bootstrap_only_record_is_reconciled_without_enable() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        let journal = store(&dir);
        reregister_journal::begin_bootstrap(&journal, &plist, dir.path()).unwrap();
        *service.disabled.lock().unwrap() = true;
        *service.outstanding.lock().unwrap() = true;
        assert_eq!(
            reregister_journal::reconcile(&journal, &service)
                .unwrap_err()
                .reason(),
            Some("reregister_pending")
        );
        *service.outstanding.lock().unwrap() = false;
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
        assert!(service.trace.lock().unwrap().is_empty(), "no enable");
        assert!(*service.disabled.lock().unwrap());
        // Unwind of such a record does not enable either.
        reregister_journal::begin_bootstrap(&journal, &plist, dir.path()).unwrap();
        reregister_journal::unwind(&journal, &service);
        assert!(service.trace.lock().unwrap().is_empty(), "no enable");
        assert_eq!(reregister_journal::pending(&journal).unwrap(), None);
    }

    #[test]
    fn a_label_the_user_disabled_stays_disabled_after_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        *service.disabled.lock().unwrap() = true;
        let journal = store(&dir);
        reregister_journal::begin(&journal, &service, &plist, dir.path()).unwrap();
        assert_eq!(
            reregister_journal::pending(&journal).unwrap().unwrap()["was_enabled"],
            json!(false)
        );
        // A second flow cannot open another record.
        assert_eq!(
            reregister_journal::begin(&journal, &service, &plist, dir.path())
                .unwrap_err()
                .reason(),
            Some("reregister_pending")
        );
        assert!(reregister_journal::reconcile(&journal, &service).unwrap());
        assert!(*service.disabled.lock().unwrap());
        assert!(!service.trace.lock().unwrap().contains(&"enable"));
    }

    #[test]
    fn stamp_round_trips_next_to_update_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let stamp = bundle();
        write_stamp(home, &stamp).unwrap();
        assert_eq!(read_stamp(home).as_ref(), Some(&stamp));
        assert!(stamp_path(home).ends_with("daemon-registration.json"));
    }
}

/// Codex r3 #6 / peilin's decision 2: every flow that dispatches a
/// registration change drops the stamp itself, just before it. This test
/// walks the app's non-test sources, finds each dispatch site, and requires a
/// `drop_stamp_before` a few lines above it; every `RegistrationChange` must
/// be used, and no unknown one.
#[cfg(test)]
mod stamp_drop_enumeration {
    use super::RegistrationChange;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Calls that unload or load the job, outside the wrappers below.
    const DISPATCH: &[&str] = &[
        ".bootstrap(&",
        ".bootstrap(plist",
        ".bootstrap(p)",
        "bootout_targeted(",
        "enable_and_bootstrap(",
        "bootstrap_checked(",
        "journaled_bootstrap(",
        "disable_and_bootout_stopped(",
        "disable_and_bootout_stopped_outcome(",
        "bootout_targeted_outcome(",
        "disable_and_bootout_seen_loaded(",
        "reregister_stopped_job(",
        "run(sm.as_ref(), action",
    ];
    /// Thin wrappers in service/mod.rs; their callers are the sites.
    const WRAPPERS: &[&str] = &[
        "run",
        "disable_and_bootout_stopped",
        "disable_and_bootout_stopped_outcome",
        "bootout_targeted_outcome",
        "disable_and_bootout_seen_loaded",
        "enable_and_bootstrap",
        "enable_and_bootstrap_checked",
        "bootstrap_checked",
        "journaled_bootstrap",
        "reregister_stopped_job",
        "bootout_targeted",
    ];
    const LOOKBACK: usize = 15;

    fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "tests" {
                    sources(&path, out);
                }
            } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                out.push(path);
            }
        }
    }

    /// Code lines with `#[cfg(..test..)] mod .. { .. }` blocks and comments
    /// removed (line numbers are not kept; only order matters).
    fn code_lines(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut lines = text.lines().peekable();
        while let Some(line) = lines.next() {
            let trimmed = line.trim();
            if trimmed.starts_with("#[cfg(")
                && trimmed.contains("test")
                && let Some(next) = lines.peek()
                && next.trim_start().starts_with("mod ")
                && next.trim_end().ends_with('{')
            {
                let mut depth = 0_i32;
                for inner in lines.by_ref() {
                    depth += inner.matches('{').count() as i32;
                    depth -= inner.matches('}').count() as i32;
                    if depth <= 0 {
                        break;
                    }
                }
                continue;
            }
            if trimmed.starts_with("//") {
                continue;
            }
            out.push(line.to_owned());
        }
        out
    }

    fn fn_name(line: &str) -> Option<&str> {
        let at = line.find("fn ")?;
        let before = &line[..at];
        if !before.split_whitespace().all(|w| {
            matches!(
                w,
                "pub" | "pub(crate)" | "pub(super)" | "async" | "const" | "unsafe"
            )
        }) {
            return None;
        }
        let rest = &line[at + 3..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
        Some(&rest[..end])
    }

    #[test]
    fn every_registration_change_drops_the_stamp_first() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        sources(&root, &mut files);
        files.sort();
        let mut sites = 0;
        let mut used = BTreeSet::new();
        let mut missing = Vec::new();
        for file in &files {
            let rel = file
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let lines = code_lines(&fs::read_to_string(file).unwrap());
            let mut current = None;
            // Codex l2r3 #3: `bootstrap_journaled` drops the stamp for the
            // change its caller passes (an argument a few lines below).
            let mut journaled_call = None;
            for (i, line) in lines.iter().enumerate() {
                if let Some(name) = fn_name(line) {
                    current = Some(name.to_owned());
                }
                if line.contains("bootstrap_journaled(") && fn_name(line).is_none() {
                    journaled_call = Some(i);
                }
                if let Some(at) = line.find("RegistrationChange::") {
                    let rest = &line[at + "RegistrationChange::".len()..];
                    let end = rest
                        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .unwrap_or(rest.len());
                    let journaled = journaled_call.is_some_and(|at| i - at <= LOOKBACK);
                    if rel != "update/registration.rs"
                        || line.contains("drop_stamp_before")
                        || journaled
                    {
                        used.insert(rest[..end].to_owned());
                    }
                }
                if !DISPATCH.iter().any(|d| line.contains(d)) || fn_name(line).is_some() {
                    continue;
                }
                let wrapper = rel == "service/mod.rs"
                    && current.as_deref().is_some_and(|f| WRAPPERS.contains(&f));
                if wrapper {
                    continue;
                }
                sites += 1;
                let from = i.saturating_sub(LOOKBACK);
                if !lines[from..i]
                    .iter()
                    .any(|l| l.contains("drop_stamp_before("))
                {
                    missing.push(format!("{rel}: {}", line.trim()));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "dispatch without a stamp drop: {missing:#?}"
        );
        assert!(
            sites >= RegistrationChange::ALL.len(),
            "only {sites} sites found"
        );
        let all: BTreeSet<String> = RegistrationChange::ALL
            .iter()
            .map(|c| format!("{c:?}"))
            .collect();
        assert_eq!(used, all, "variants used vs declared");
    }

    #[test]
    fn a_registration_change_forgets_the_stamp_before_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let update_json = crate::update::cache::path(dir.path());
        // Reseed for every variant: each one must drop a present stamp, not
        // just observe the one the first variant already removed.
        for change in RegistrationChange::ALL {
            super::write_stamp(
                dir.path(),
                &super::RegistrationStamp::from_bundle("0.3.6", None),
            )
            .unwrap();
            assert!(super::read_stamp(dir.path()).is_some(), "{change:?}");
            super::drop_stamp_before(&update_json, change);
            assert_eq!(super::read_stamp(dir.path()), None, "{change:?}");
        }
    }
}
