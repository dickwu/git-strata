//! The launch gate (Codex r3 #1): one cross-process `flock` on
//! `<config dir>/launch.lock` that serializes `git-strata daemon stop` /
//! `start` with every launch the desktop app dispatches on its own
//! (supervisor, Restart, Install). The CLI holds it from writing
//! `stop_intent.json` until launchd has dropped the job; the app holds it
//! from reading the intent until its `bootstrap`/`kickstart` returned. So a
//! CLI stop is either wholly before an app launch (the app sees the intent
//! and does not launch) or wholly after it (its bootout unloads the job).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The lock file, next to the daemon socket.
pub const LOCK: &str = "launch.lock";
/// `git-strata daemon stop`'s recorded intent (removed by `daemon start`
/// and the app's Start).
pub const STOP_INTENT: &str = "stop_intent.json";
/// The app dispatched a `bootstrap`/`kickstart` whose launchctl child had
/// not exited when the app let go of the gate (it outlived its deadline and
/// can still land). Written before dispatch; removed once the app sees the
/// child gone. See [`Inflight`] for how long it holds.
pub const INFLIGHT: &str = "launch_inflight.json";
/// The app's hard ceiling on a state-changing launchctl child (SIGTERM 60 s
/// after spawn, SIGKILL 10 s later) plus a margin. A marker younger than
/// this stands for a child the app can still be waiting on; past it, only a
/// child seen running (one the app no longer polices, e.g. after the app
/// died) keeps it, and `daemon stop` then proceeds and re-checks instead of
/// waiting further (peilin's decision, mythos plan slice 4).
pub const LAUNCH_CEILING: Duration = Duration::from_secs(75);

/// What the in-flight marker says about an app launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inflight {
    /// No marker, or one past [`LAUNCH_CEILING`] with no launch child seen.
    Settled,
    /// A marker younger than [`LAUNCH_CEILING`] (or one without a readable
    /// mtime): the child may still be running under the app's ceiling.
    Fresh,
    /// Past [`LAUNCH_CEILING`] and a label-changing launchctl for this login
    /// is still running: nothing will stop it in a bounded time.
    Overdue,
    /// Past [`LAUNCH_CEILING`] and the probe for such a launchctl failed
    /// (Codex l2r2 #3): not waited on, but not "settled" either, so `daemon
    /// stop` still runs its bounded recheck.
    Unknown,
}

/// A label change the app runs, as `pgrep -f` sees it, for this login's
/// domain only: `/bin/launchctl disable|enable|bootout gui/<uid>/<label>`
/// and `/bin/launchctl bootstrap gui/<uid> <home>/Library/LaunchAgents/<label>.plist`.
/// A late `kickstart` needs no match: it cannot load an unloaded job.
pub fn agent_mutation_pattern(uid: u32) -> String {
    format!(
        "^/bin/launchctl ((disable|enable|bootout) gui/{uid}/com[.]gwd[.]git-stratad|bootstrap gui/{uid} /.*/com[.]gwd[.]git-stratad[.]plist)$"
    )
}

/// Whether a label change by `launchctl` is running for this login (a fixed
/// `pgrep -f` of [`agent_mutation_pattern`], bounded by `wait`). `None` when
/// pgrep fails or does not answer in time.
pub fn agent_mutation_running(wait: Duration) -> Option<bool> {
    use std::process::{Command, Stdio};
    // SAFETY: getuid has no failure mode.
    let uid = unsafe { libc::getuid() };
    let mut child = Command::new("/usr/bin/pgrep")
        .arg("-f")
        .arg(agent_mutation_pattern(uid))
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let began = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Some(true),
                    Some(1) => Some(false),
                    _ => None,
                };
            }
            Ok(None) if began.elapsed() < wait => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                // Our own unreaped pgrep: SIGTERM, then reap it off-thread.
                // SAFETY: kill on our own child's pid has no memory effects.
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
                std::thread::spawn(move || child.wait());
                return None;
            }
        }
    }
}

const POLL: Duration = Duration::from_millis(50);

/// A held gate; dropping it closes the file and releases the lock.
#[derive(Debug)]
pub struct LaunchGate {
    _file: File,
    dir: PathBuf,
}

impl LaunchGate {
    /// Take the gate, polling up to `wait`. A timeout is `WouldBlock`.
    pub fn acquire(config_dir: &Path, wait: Duration) -> io::Result<LaunchGate> {
        fs::create_dir_all(config_dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config_dir.join(LOCK))?;
        let began = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(LaunchGate {
                        _file: file,
                        dir: config_dir.to_path_buf(),
                    });
                }
                Err(TryLockError::WouldBlock) if began.elapsed() < wait => {
                    std::thread::sleep(POLL);
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        ErrorKind::WouldBlock,
                        "another daemon start or stop holds the launch gate",
                    ));
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Whether a CLI stop is recorded. Strict: only a missing file is "no".
    pub fn stop_intended(&self) -> io::Result<bool> {
        stop_intended(&self.dir)
    }

    /// Record a CLI stop durably (tmp, fsync, rename, fsync dir).
    pub fn record_stop_intent(&self, body: &str) -> io::Result<()> {
        record_stop_intent(&self.dir, body)
    }

    /// Leave the in-flight marker (see [`INFLIGHT`]).
    pub fn mark_inflight(&self) -> io::Result<()> {
        // Codex l2r2 #1: replaced, never written through a symlink or a
        // hard link at the path; durable before the launch it stands for.
        let body = format!("{{\"pid\":{}}}\n", std::process::id());
        crate::safe_file::write_atomic(&self.dir.join(INFLIGHT), body.as_bytes(), 0o600, true)
    }

    pub fn clear_inflight(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(INFLIGHT)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// A launch child of the app may still land under the app's ceiling.
    /// Strict: an unreadable marker counts as fresh.
    pub fn inflight_live(&self) -> bool {
        self.inflight(|| None) == Inflight::Fresh
    }

    /// The marker's state. `child_running` (a bounded probe such as
    /// [`agent_mutation_running`]) is asked only for a marker past
    /// [`LAUNCH_CEILING`]; a failed probe (`None`) never extends it
    /// ([`Inflight::Unknown`]).
    pub fn inflight(&self, child_running: impl FnOnce() -> Option<bool>) -> Inflight {
        inflight_at(&self.dir, std::time::SystemTime::now(), child_running)
    }

    /// The user asked to start: drop the intent. A missing file is fine.
    pub fn clear_stop_intent(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(STOP_INTENT)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn inflight_at(
    dir: &Path,
    now: std::time::SystemTime,
    child_running: impl FnOnce() -> Option<bool>,
) -> Inflight {
    let fresh = match fs::symlink_metadata(dir.join(INFLIGHT)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Inflight::Settled,
        Err(_) => true,
        Ok(meta) => meta.modified().map_or(true, |at| at + LAUNCH_CEILING > now),
    };
    if fresh {
        return Inflight::Fresh;
    }
    match child_running() {
        Some(true) => Inflight::Overdue,
        Some(false) => Inflight::Settled,
        None => Inflight::Unknown,
    }
}

/// [`LaunchGate::record_stop_intent`] without the gate: `daemon stop` going
/// ahead of an app that held the gate past stop's wait (Codex l2r1 #2;
/// peilin: stop always proceeds). The write is atomic either way.
pub fn record_stop_intent(config_dir: &Path, body: &str) -> io::Result<()> {
    // The temp file is created O_EXCL|O_NOFOLLOW (Codex l2r2 #1).
    crate::safe_file::write_atomic(&config_dir.join(STOP_INTENT), body.as_bytes(), 0o600, true)
}

/// [`LaunchGate::stop_intended`] without the gate (a read for display).
pub fn stop_intended(config_dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(config_dir.join(STOP_INTENT)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_excludes_a_second_holder_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        let err = LaunchGate::acquire(dir.path(), Duration::from_millis(60)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        drop(gate);
        LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
    }

    #[test]
    fn the_intent_round_trips_and_a_missing_one_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(!gate.stop_intended().unwrap());
        gate.clear_stop_intent().unwrap();
        gate.record_stop_intent("{}\n").unwrap();
        assert!(gate.stop_intended().unwrap());
        assert!(stop_intended(dir.path()).unwrap());
        gate.clear_stop_intent().unwrap();
        assert!(!gate.stop_intended().unwrap());
    }

    fn past_the_ceiling() -> std::time::SystemTime {
        std::time::SystemTime::now() + LAUNCH_CEILING + Duration::from_secs(1)
    }

    #[test]
    fn the_inflight_marker_is_live_until_cleared_or_expired() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(!gate.inflight_live());
        gate.mark_inflight().unwrap();
        assert!(gate.inflight_live());
        // A fresh marker never asks the probe.
        assert_eq!(gate.inflight(|| panic!("probed")), Inflight::Fresh);
        let later = past_the_ceiling();
        assert_eq!(
            inflight_at(dir.path(), later, || Some(false)),
            Inflight::Settled,
            "it expires"
        );
        gate.clear_inflight().unwrap();
        assert!(!gate.inflight_live());
        assert_eq!(gate.inflight(|| panic!("probed")), Inflight::Settled);
        gate.clear_inflight().unwrap();
    }

    #[test]
    fn a_stale_marker_stays_live_while_a_launch_child_runs() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        gate.mark_inflight().unwrap();
        assert_eq!(
            inflight_at(dir.path(), past_the_ceiling(), || Some(true)),
            Inflight::Overdue
        );
    }

    #[test]
    fn a_stale_marker_without_a_child_is_dead() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        gate.mark_inflight().unwrap();
        assert_eq!(
            inflight_at(dir.path(), past_the_ceiling(), || Some(false)),
            Inflight::Settled
        );
    }

    #[test]
    fn a_failed_probe_does_not_extend_a_stale_marker() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        gate.mark_inflight().unwrap();
        assert_eq!(
            inflight_at(dir.path(), past_the_ceiling(), || None),
            Inflight::Unknown
        );
    }

    #[test]
    fn the_mutation_pattern_is_the_one_the_app_matches() {
        let p = agent_mutation_pattern(501);
        assert!(p.starts_with("^/bin/launchctl ") && p.ends_with('$'));
        assert!(p.contains("gui/501/com[.]gwd[.]git-stratad"));
        assert!(!p.contains("kickstart"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_label_change_runs_during_tests() {
        // Read-only pgrep; nothing changes the agent's label while tests run.
        assert_eq!(agent_mutation_running(Duration::from_secs(5)), Some(false));
    }

    /// Codex l2r2 #1: the in-flight marker and the stop intent are
    /// replaced (temp file + rename), never written through whatever sits
    /// at their path: a symlink or a second hard link keeps its target's
    /// bytes.
    #[test]
    fn markers_never_write_through_a_symlink_or_a_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        let other = dir.path().join("other.txt");
        fs::write(&victim, "precious\n").unwrap();
        fs::write(&other, "also precious\n").unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join(INFLIGHT)).unwrap();
        fs::hard_link(&other, dir.path().join(STOP_INTENT)).unwrap();
        gate.mark_inflight().unwrap();
        gate.record_stop_intent("{}\n").unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious\n");
        assert_eq!(fs::read_to_string(&other).unwrap(), "also precious\n");
        let inflight = fs::symlink_metadata(dir.path().join(INFLIGHT)).unwrap();
        assert!(inflight.file_type().is_file(), "the symlink was replaced");
        assert!(gate.inflight_live());
        assert!(gate.stop_intended().unwrap());
        assert_eq!(
            fs::read_to_string(dir.path().join(STOP_INTENT)).unwrap(),
            "{}\n"
        );
    }

    #[test]
    fn an_unreadable_intent_is_an_error_not_a_no() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("cfg");
        fs::create_dir(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
        let result = stop_intended(&sub);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        // Root can read anything; everyone else gets PermissionDenied.
        if let Err(e) = result {
            assert_eq!(e.kind(), ErrorKind::PermissionDenied);
        }
    }
}
