//! `flow run --detach`: starts the runner of a prepared run in the background,
//! and returns once that runner has taken over the run or could not.

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use strata_flow::RunState;
use strata_flow::run::RunLock;
use strata_handoff::{Layout, io_error};
use strata_types::{Code, StrataError};

use crate::envelope::Envelope;

/// How long the runner may take to begin. It first asks the daemon for up to
/// three features, and waits up to 5 s for each answer.
const START_WAIT: Duration = Duration::from_secs(20);
const START_POLL: Duration = Duration::from_millis(20);

enum Start {
    /// The runner took `run.lock`.
    Running,
    /// It exited without ever taking it.
    Exited(ExitStatus),
    /// Neither within the limit.
    Pending,
}

/// After an error the run is still `queued`: it can be resumed or canceled.
pub(super) fn launch(layout: &Layout, flow: &str) -> Envelope {
    let log = layout.runner_log();
    let mut data = json!({
        "run_id": layout.run_id(),
        "flow": flow,
        "state": RunState::Queued.as_str(),
        "detached": true,
        "pid": null,
        "handoff_dir": layout.run_dir(),
        "log": log,
    });
    let mut child = match spawn(layout, &log) {
        Ok(child) => child,
        Err(e) => return Envelope::err_with(io_error(e), data),
    };
    let error = match await_start(layout, &mut child, START_WAIT) {
        Ok(Start::Running) => {
            data["pid"] = json!(child.id());
            return Envelope::ok(data);
        }
        Ok(Start::Exited(status)) => reported(&log).unwrap_or_else(|| failed(status)),
        Ok(Start::Pending) => {
            data["pid"] = json!(child.id());
            pending()
        }
        Err(e) => io_error(e),
    };
    eprintln!(
        "flow {flow}: run {} has no runner yet; see {}, then resume or cancel it",
        layout.run_id(),
        log.display()
    );
    Envelope::err_with(error, data)
}

fn spawn(layout: &Layout, log: &Path) -> std::io::Result<Child> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(log)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["flow", "_run", "--run", layout.run_id().as_str()])
        // The caller's directory is often a session workspace, which could
        // then not be removed or synced before the run ends.
        .current_dir(layout.run_dir())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let inherited = descriptors();
    // SAFETY: between fork and exec the closure calls only setsid() and
    // fcntl(), which are async-signal-safe, and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            // A session of its own: neither the exit of this process nor a
            // terminal hangup ends the runner.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            for &fd in &inherited {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// Every open descriptor from 3 up. If the runner kept one that the caller
/// passed on, then whoever reads it to its end (`3>&1 | cat`) would wait for
/// the whole run.
fn descriptors() -> Vec<i32> {
    match std::fs::read_dir("/dev/fd") {
        Ok(entries) => entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .filter(|&fd| fd > 2)
            .collect(),
        // SAFETY: getdtablesize() has no preconditions.
        Err(_) => (3..unsafe { libc::getdtablesize() }).collect(),
    }
}

/// The runner writes its PID into `run.lock` once it holds it. Only that text
/// is read: trying the lock could make the runner fail to get it.
fn await_start(layout: &Layout, child: &mut Child, limit: Duration) -> std::io::Result<Start> {
    let deadline = Instant::now() + limit;
    loop {
        // In this order: a short run can be over by now.
        let exited = child.try_wait()?;
        if RunLock::last_pid(layout) == Some(child.id()) {
            return Ok(Start::Running);
        }
        if let Some(status) = exited {
            return Ok(Start::Exited(status));
        }
        if Instant::now() >= deadline {
            return Ok(Start::Pending);
        }
        std::thread::sleep(START_POLL);
    }
}

/// The error of the envelope that the runner left in its log.
fn reported(log: &Path) -> Option<StrataError> {
    let text = std::fs::read_to_string(log).ok()?;
    text.lines().rev().find_map(|line| {
        let mut envelope: Value = serde_json::from_str(line).ok()?;
        serde_json::from_value(envelope.get_mut("error")?.take()).ok()
    })
}

fn failed(status: ExitStatus) -> StrataError {
    StrataError::new(
        Code::Unknown,
        "the detached runner exited before it took over the run",
    )
    .with_detail(json!({
        "reason": "flow_detach_failed", "exit": status.code(), "signal": status.signal(),
    }))
}

fn pending() -> StrataError {
    StrataError::new(
        Code::Unknown,
        "the detached runner has not taken over the run yet, but it still may; do not start another run",
    )
    .with_detail(json!({"reason": "flow_detach_pending", "retry_safe": false}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use strata_types::RunId;

    fn layout(root: &Path) -> Layout {
        let layout = Layout::new(root, RunId::try_from("r-k3q7xm2abc".to_owned()).unwrap());
        std::fs::create_dir_all(layout.flow()).unwrap();
        layout
    }

    fn sh(script: &str) -> Child {
        Command::new("sh").args(["-c", script]).spawn().unwrap()
    }

    #[test]
    fn a_runner_begins_by_naming_itself_in_the_run_lock() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let limit = Duration::from_secs(20);

        let mut child = sh("exit 3");
        let start = await_start(&layout, &mut child, limit).unwrap();
        assert!(matches!(start, Start::Exited(status) if status.code() == Some(3)));

        // It has begun even if the run is over before anybody looks.
        let mut child = sh("exit 3");
        child.wait().unwrap();
        std::fs::write(layout.run_lock(), format!("{}\n", child.id())).unwrap();
        let start = await_start(&layout, &mut child, limit).unwrap();
        assert!(matches!(start, Start::Running));

        // The lock names an earlier runner; this one is slow.
        let mut child = sh("sleep 20");
        let start = await_start(&layout, &mut child, Duration::from_millis(100)).unwrap();
        assert!(matches!(start, Start::Pending));
        assert!(child.try_wait().unwrap().is_none(), "it is left alone");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn the_runners_last_envelope_is_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runner.log");
        assert_eq!(reported(&log), None);
        std::fs::write(&log, "flow x: starting\n{\"ok\":true,\"error\":null}\n").unwrap();
        assert_eq!(reported(&log), None);
        let error = StrataError::new(Code::Busy, "down").with_detail(json!({"reason": "r"}));
        let line = Envelope::err(error.clone()).line();
        std::fs::write(&log, format!("flow x: starting\n{line}flow x: bye\n")).unwrap();
        assert_eq!(reported(&log), Some(error));
    }
}
