//! The launch gate (Codex r3 #1): one cross-process `flock` on
//! `<config dir>/launch.lock` that serializes `git-strata daemon stop` /
//! `start` with every launch the desktop app dispatches on its own
//! (supervisor, Restart, Install). The CLI holds it from writing
//! `stop_intent.json` until launchd has dropped the job; the app holds it
//! from reading the intent until its `bootstrap`/`kickstart` returned. So a
//! CLI stop is either wholly before an app launch (the app sees the intent
//! and does not launch) or wholly after it (its bootout unloads the job).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The lock file, next to the daemon socket.
pub const LOCK: &str = "launch.lock";
/// `git-strata daemon stop`'s recorded intent (removed by `daemon start`
/// and the app's Start).
pub const STOP_INTENT: &str = "stop_intent.json";
/// The app dispatched a `bootstrap`/`kickstart` whose launchctl child had
/// not exited when the app let go of the gate (it outlived its deadline and
/// can still land). Live for [`INFLIGHT_TTL`] from its mtime, or until the
/// app's next launch finds the child gone and removes it.
pub const INFLIGHT: &str = "launch_inflight.json";
/// Past the app's hard ceiling on a state-changing launchctl child (SIGTERM
/// 60 s after spawn, SIGKILL 10 s later), so a live marker always outlasts
/// the child it stands for.
pub const INFLIGHT_TTL: Duration = Duration::from_secs(120);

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
        let path = self.dir.join(STOP_INTENT);
        let tmp = self
            .dir
            .join(format!(".{STOP_INTENT}.{}.tmp", std::process::id()));
        let result = (|| {
            let mut file = File::create(&tmp)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            File::open(&self.dir)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Leave the in-flight marker (see [`INFLIGHT`]).
    pub fn mark_inflight(&self) -> io::Result<()> {
        let path = self.dir.join(INFLIGHT);
        let body = format!("{{\"pid\":{}}}\n", std::process::id());
        let mut file = File::create(&path)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()
    }

    pub fn clear_inflight(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(INFLIGHT)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// A launch child of the app may still land. Strict: an unreadable
    /// marker counts as live (it still expires with its mtime).
    pub fn inflight_live(&self) -> bool {
        inflight_live_at(&self.dir, std::time::SystemTime::now())
    }

    /// The user asked to start: drop the intent. A missing file is fine.
    pub fn clear_stop_intent(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(STOP_INTENT)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn inflight_live_at(dir: &Path, now: std::time::SystemTime) -> bool {
    match fs::symlink_metadata(dir.join(INFLIGHT)) {
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(meta) => meta
            .modified()
            .map_or(true, |at| at + INFLIGHT_TTL > now),
    }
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

    #[test]
    fn the_inflight_marker_is_live_until_cleared_or_expired() {
        let dir = tempfile::tempdir().unwrap();
        let gate = LaunchGate::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(!gate.inflight_live());
        gate.mark_inflight().unwrap();
        assert!(gate.inflight_live());
        let later = std::time::SystemTime::now() + INFLIGHT_TTL + Duration::from_secs(1);
        assert!(!inflight_live_at(dir.path(), later), "it expires");
        gate.clear_inflight().unwrap();
        assert!(!gate.inflight_live());
        gate.clear_inflight().unwrap();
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
