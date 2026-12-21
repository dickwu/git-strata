//! `--wait-pid <pid>` process identity (§ flow pre-wait).
//!
//! A PID alone is not enough: the OS reuses PIDs, so a later process with the
//! same number must never keep a run waiting. At `flow run` time the target's
//! start time is captured; while waiting, the PID counts as the same process
//! only while it is alive, not a zombie, and still has that start time.

use std::io;

/// Whether `pid` currently names a process (a zombie still does).
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

enum Identity {
    Start(String),
    /// Exited and not yet reaped.
    Zombie,
    /// Alive, but its start time cannot be read.
    Unknown,
}

#[cfg(target_os = "macos")]
fn identity(pid: u32) -> Identity {
    let Ok(pid) = libc::c_int::try_from(pid) else {
        return Identity::Unknown;
    };
    // SAFETY: proc_bsdinfo is plain data; zeroed is a valid initial value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let Ok(size) = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) else {
        return Identity::Unknown;
    };
    // SAFETY: the buffer is a proc_bsdinfo of exactly `size` bytes.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<libc::c_void>(),
            size,
        )
    };
    if rc != size {
        // A zombie answers kill(pid, 0) but proc_pidinfo fails with ESRCH.
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return Identity::Zombie;
        }
        return Identity::Unknown;
    }
    if info.pbi_status == libc::SZOMB {
        return Identity::Zombie;
    }
    Identity::Start(format!(
        "{}:{}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(target_os = "linux")]
fn identity(pid: u32) -> Identity {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return Identity::Unknown;
    };
    // The command name may contain spaces and parentheses; fields follow the
    // last ')'. Field 3 (state) is the first one after it, field 22
    // (starttime) the 20th.
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return Identity::Unknown;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.first() == Some(&"Z") {
        return Identity::Zombie;
    }
    fields.get(19).map_or(Identity::Unknown, |start| {
        Identity::Start((*start).to_owned())
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn identity(pid: u32) -> Identity {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
    else {
        return Identity::Unknown;
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if out.status.success() && !text.is_empty() {
        Identity::Start(text)
    } else {
        Identity::Unknown
    }
}

/// The start time of the live process `pid`, or `None` if it has exited
/// (or is a zombie) or cannot be inspected.
pub fn process_start(pid: u32) -> Option<String> {
    if !alive(pid) {
        return None;
    }
    match identity(pid) {
        Identity::Start(start) => Some(start),
        Identity::Zombie | Identity::Unknown => None,
    }
}

/// Whether `pid` is still the process whose start time was `start`.
/// Without a recorded start time, only liveness is checked.
pub fn same_process_alive(pid: u32, start: Option<&str>) -> bool {
    if !alive(pid) {
        return false;
    }
    match (identity(pid), start) {
        (Identity::Zombie, _) => false,
        // Alive but uninspectable (another user's process): assume it is
        // still the same one rather than skipping the wait.
        (Identity::Unknown, _) | (_, None) => true,
        (Identity::Start(now), Some(start)) => now == start,
    }
}

/// Whether `pid` does not name a live process: it does not exist, or it is a
/// zombie. An existing process whose start time cannot be read is not gone.
pub fn process_gone(pid: u32) -> bool {
    !alive(pid) || matches!(identity(pid), Identity::Zombie)
}
