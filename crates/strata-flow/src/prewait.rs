//! Process identity, for `--wait-pid <pid>` (§ flow pre-wait) and for the
//! runner recorded in `flow/run.lock`.
//!
//! A PID alone is not enough: the OS reuses PIDs, so a later process with the
//! same number must never keep a run waiting, or be taken for the runner.
//! [`process_identity`] is what gets recorded. A record without one is
//! compared by the process's start time.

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

/// `proc_uniqidentifierinfo` of `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct UniqueId {
    uuid: [u8; 16],
    unique_id: u64,
    parent_unique_id: u64,
    id_version: i32,
    original_parent_id_version: i32,
    reserved: [u64; 2],
}

#[cfg(target_os = "macos")]
const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// What tells the live process `pid` from every other one, before or after
/// it: `<boot session>:<unique ID>`. The kernel hands out each unique ID once
/// per boot, keeps it across `exec`, and shows it for every user's processes.
/// `None` if `pid` has exited or is a zombie.
#[cfg(target_os = "macos")]
pub fn process_identity(pid: u32) -> Option<String> {
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: UniqueId is plain data; zeroed is a valid initial value.
    let mut info: UniqueId = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<UniqueId>()).ok()?;
    // SAFETY: the buffer is a UniqueId of exactly `size` bytes.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDUNIQIDENTIFIERINFO,
            0,
            (&raw mut info).cast::<libc::c_void>(),
            size,
        )
    };
    if rc != size {
        return None;
    }
    Some(format!("{}:{}", boot_session()?, info.unique_id))
}

/// This boot's UUID. Not `kern.boottime`: that moves with every change of
/// the clock.
#[cfg(target_os = "macos")]
fn boot_session() -> Option<String> {
    let mut uuid = [0u8; 64];
    let mut len = uuid.len();
    // SAFETY: the kernel writes at most `len` bytes into the buffer.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            uuid.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let uuid = std::ffi::CStr::from_bytes_until_nul(uuid.get(..len)?).ok()?;
    uuid.to_str()
        .ok()
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
}

/// No such ID here: records are compared by start time.
#[cfg(not(target_os = "macos"))]
pub fn process_identity(_pid: u32) -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
fn boot_session() -> Option<String> {
    None
}

/// Whether `identity` was recorded before this boot: neither that process nor
/// anything it started is alive.
pub(crate) fn before_this_boot(identity: &str) -> bool {
    match (identity.split_once(':'), boot_session()) {
        (Some((then, _)), Some(now)) => then != now,
        _ => false,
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

/// Whether `pid` is still the process recorded with this identity or, in a
/// record without one, this start time. What could be read then and cannot be
/// read now belonged to another process. Without either, only liveness is
/// checked.
pub fn same_process_alive(pid: u32, recorded: Option<&str>, start: Option<&str>) -> bool {
    if recorded.is_some() {
        return process_identity(pid).as_deref() == recorded;
    }
    if !alive(pid) {
        return false;
    }
    match (identity(pid), start) {
        (Identity::Zombie, _) => false,
        (_, None) => true,
        (Identity::Unknown, Some(_)) => false,
        (Identity::Start(now), Some(start)) => now == start,
    }
}

/// Whether `pid` does not name a live process: it does not exist, or it is a
/// zombie. An existing process whose start time cannot be read is not gone.
pub fn process_gone(pid: u32) -> bool {
    !alive(pid) || matches!(identity(pid), Identity::Zombie)
}
