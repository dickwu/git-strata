//! Open files under a directory (§5.11): fds, mapped regions and cwd/root of
//! every same-uid process, through libproc.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_types::{Code, StrataError};

use crate::Result;

/// A process's hold on a file under some directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFile {
    pub pid: i32,
    /// Process name from `proc_name`, for people.
    pub command: String,
    /// Absolute path of the held file or directory, as the kernel reports it.
    pub path: PathBuf,
    pub hold: Hold,
    /// The wire value and the move policy keep treating both directories as `Cwd`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub root: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hold {
    /// An open file descriptor.
    Fd,
    /// A file mapped into memory (dlopen'd `.node` module, mmap).
    Mapped,
    /// The process's current or root directory is inside.
    Cwd,
}

// ---- libproc pieces libc does not define (sys/proc_info.h) ----

const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
const PROC_FP_CLEXEC: u32 = 2;
const PROC_FLAG_EXEC: u32 = 0x4000;
/// Like PROC_PIDREGIONPATHINFO (8) but only vnode-backed regions: the same
/// answer for "mapped files" at a tenth of the syscalls (~0.3 s vs 2.4 s here).
const PROC_PIDREGIONPATHINFO2: libc::c_int = 22;

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcRegionInfo {
    pri_protection: u32,
    pri_max_protection: u32,
    pri_inheritance: u32,
    pri_flags: u32,
    pri_offset: u64,
    pri_behavior: u32,
    pri_user_wired_count: u32,
    pri_user_tag: u32,
    pri_pages_resident: u32,
    pri_pages_shared_now_private: u32,
    pri_pages_swapped_out: u32,
    pri_pages_dirtied: u32,
    pri_ref_count: u32,
    pri_shadow_depth: u32,
    pri_share_mode: u32,
    pri_private_pages_resident: u32,
    pri_shared_pages_resident: u32,
    pri_obj_id: u32,
    pri_depth: u32,
    pri_address: u64,
    pri_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcRegionWithPathInfo {
    prp_prinfo: ProcRegionInfo,
    prp_vip: libc::vnode_info_path,
}

const _: () = assert!(std::mem::size_of::<ProcFileInfo>() == 24);
const _: () = assert!(std::mem::size_of::<ProcRegionInfo>() == 96);

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn set_errno(e: i32) {
    // SAFETY: errno is this thread's own.
    unsafe { *libc::__error() = e }
}

fn scan_error(what: &str, pid: i32, e: i32) -> StrataError {
    StrataError::new(Code::Unknown, format!("open-file scan failed: {what} (pid {pid}): errno {e}"))
        .with_detail(json!({ "reason": "open_files_scan", "call": what, "pid": pid, "errno": e }))
}

fn vip_path(v: &libc::vnode_info_path) -> &[u8] {
    // SAFETY: vip_path is MAXPATHLEN c_chars laid out contiguously.
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(v.vip_path.as_ptr() as *const u8, std::mem::size_of_val(&v.vip_path)) };
    let n = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..n]
}

/// `dir`'s canonical path from the kernel, or `None` when it cannot hold
/// anything (missing, not a directory, a symlink).
fn canonical_dir(dir: &Path) -> Result<Option<Vec<u8>>> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
    {
        Ok(f) => f,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)) => return Ok(None),
        Err(e) => {
            return Err(StrataError::new(Code::Unknown, format!("open {}: {e}", dir.display())).with_detail(
                json!({ "reason": "open_files_scan", "path": dir.to_string_lossy(), "errno": e.raw_os_error() }),
            ));
        }
    };
    let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: F_GETPATH writes at most MAXPATHLEN bytes into buf.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        let e = errno();
        return Err(StrataError::new(Code::Unknown, format!("F_GETPATH {}: errno {e}", dir.display()))
            .with_detail(json!({ "reason": "open_files_scan", "path": dir.to_string_lossy(), "errno": e })));
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    buf.truncate(n);
    Ok(Some(buf))
}

/// `path` is `c` or below it, by bytes.
fn is_under(path: &[u8], c: &[u8]) -> bool {
    if path == c {
        return true;
    }
    if c.ends_with(b"/") {
        return path.starts_with(c);
    }
    path.len() > c.len() && path.starts_with(c) && path[c.len()] == b'/'
}

fn all_pids() -> Result<Vec<i32>> {
    let mut cap = 4096usize;
    loop {
        let mut buf = vec![0i32; cap];
        // SAFETY: buffer of cap ints.
        let n = unsafe {
            libc::proc_listallpids(buf.as_mut_ptr() as *mut libc::c_void, (cap * std::mem::size_of::<i32>()) as i32)
        };
        // libproc answers a failure with 0, never with a negative number, and this process is
        // always on the list.
        if n <= 0 {
            return Err(scan_error("proc_listallpids", 0, errno()));
        }
        let n = n as usize;
        if n >= cap {
            cap *= 2;
            continue;
        }
        buf.truncate(n);
        buf.retain(|&p| p > 0);
        return Ok(buf);
    }
}

/// Keep the kernel's directory slots distinct even when both paths coincide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observed {
    Cwd,
    Root,
    Fd { cloexec: bool },
    Mapped,
}

type Holds = Vec<(Vec<u8>, Observed)>;

/// A scan returns `None` when the process is gone or inaccessible.
fn descriptors(pid: i32) -> Result<Option<Vec<libc::proc_fdinfo>>> {
    let skip = |e: i32| e == libc::ESRCH || e == libc::EPERM;
    // SAFETY: a null buffer asks for the needed size.
    let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    // The size always includes some spare room, so 0 is a failure.
    if need <= 0 {
        let e = errno();
        if skip(e) {
            return Ok(None);
        }
        return Err(scan_error("PROC_PIDLISTFDS", pid, e));
    }
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    let cap = need as usize / entry + 64;
    let mut fds: Vec<libc::proc_fdinfo> = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; cap];
    // Here 0 is also the answer for a process without descriptors. Only a failure sets errno,
    // and a success leaves what an earlier call set, so errno is cleared first.
    set_errno(0);
    // SAFETY: buffer of cap proc_fdinfo.
    let got = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr() as *mut libc::c_void, (cap * entry) as i32)
    };
    if got < 0 || (got == 0 && errno() != 0) {
        let e = errno();
        if skip(e) {
            return Ok(None);
        }
        return Err(scan_error("PROC_PIDLISTFDS", pid, e));
    }
    fds.truncate(got as usize / entry);
    Ok(Some(fds))
}

fn holds_of(pid: i32, keep: &dyn Fn(&[u8]) -> bool) -> Result<Option<Holds>> {
    let mut out = Vec::new();

    // cwd and root directory.
    let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: buffer is a proc_vnodepathinfo.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut vpi as *mut _ as *mut libc::c_void,
            size,
        )
    };
    if n <= 0 {
        match errno() {
            libc::ESRCH => return Ok(None),
            // No cwd to report (`vpi` is still zero), but the process may hold other files.
            // ENOENT: the cwd went away with its volume (ejected by force) and stays gone.
            // EPERM: it is protected from us, or this is another user's process, which the
            // list of descriptors below refuses as well.
            libc::ENOENT | libc::EPERM => {}
            e => return Err(scan_error("PROC_PIDVNODEPATHINFO", pid, e)),
        }
    }
    for (p, kind) in [
        (vip_path(&vpi.pvi_cdir), Observed::Cwd),
        (vip_path(&vpi.pvi_rdir), Observed::Root),
    ] {
        if !p.is_empty() && keep(p) {
            out.push((p.to_vec(), kind));
        }
    }

    // File descriptors.
    let Some(fds) = descriptors(pid)? else {
        return Ok(None);
    };
    for fd in fds.iter().filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
        let mut info: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<VnodeFdInfoWithPath>() as i32;
        // SAFETY: buffer is a vnode_fdinfowithpath.
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                &mut info as *mut _ as *mut libc::c_void,
                size,
            )
        };
        if n <= 0 {
            let e = errno();
            match e {
                // The fd was closed (or the process exited) since the listing, or
                // its file is protected from us.
                libc::EBADF | libc::ENOENT | libc::EPERM => continue,
                libc::ESRCH => return Ok(None),
                e => return Err(scan_error("PROC_PIDFDVNODEPATHINFO", pid, e)),
            }
        }
        // The calling process's own event-only descriptors (FSEvents opens
        // the watch root and its ancestors `O_EVTONLY` for
        // `kFSEventStreamCreateFlagWatchRoot`, which strata-apfs no longer
        // sets since 2026-10-27; kept for any other): they never keep a file busy
        // and belong to the daemon's own Trackers, which it drops itself
        // [实现时补的决定].
        let evt = info.pfi.fi_openflags & libc::O_EVTONLY as u32 != 0;
        if pid == own_pid() && evt {
            continue;
        }
        let p = vip_path(&info.pvip);
        if !p.is_empty() && keep(p) {
            let cloexec = info.pfi.fi_status & PROC_FP_CLEXEC != 0;
            out.push((p.to_vec(), Observed::Fd { cloexec }));
        }
    }

    // Mapped regions, from address 0 upward. A non-positive return is the end.
    let mut addr: u64 = 0;
    loop {
        let mut r: ProcRegionWithPathInfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<ProcRegionWithPathInfo>() as i32;
        // SAFETY: buffer is a proc_regionwithpathinfo.
        let n = unsafe {
            libc::proc_pidinfo(pid, PROC_PIDREGIONPATHINFO2, addr, &mut r as *mut _ as *mut libc::c_void, size)
        };
        if n < size {
            break;
        }
        let p = vip_path(&r.prp_vip);
        if !p.is_empty() && keep(p) {
            out.push((p.to_vec(), Observed::Mapped));
        }
        let next = r.prp_prinfo.pri_address.saturating_add(r.prp_prinfo.pri_size);
        if next <= addr {
            break;
        }
        addr = next;
    }
    Ok(Some(out))
}

fn process_info(pid: i32) -> std::result::Result<libc::proc_bsdinfo, i32> {
    let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&bi) as i32;
    // SAFETY: buffer is a proc_bsdinfo.
    let n =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut bi).cast(), size) };
    if n == size {
        Ok(bi)
    } else {
        Err(if n <= 0 { errno() } else { libc::EIO })
    }
}

/// `pid`'s parent, or `None` when it cannot be read.
pub fn process_parent(pid: i32) -> Option<i32> {
    process_info(pid).ok().map(|bi| bi.pbi_ppid as i32)
}

/// A concurrent fork copies even short-lived descriptors (including the one
/// in `canonical_dir`). The parent can have closed its copy by this point.
/// A child's cwd, mappings and descriptors that survive exec still count.
fn checked_holds(pid: i32, keep: &dyn Fn(&[u8]) -> bool) -> Result<Option<Holds>> {
    let Some(mut holds) = holds_of(pid, keep)? else {
        return Ok(None);
    };
    let cloexec = |h: &(Vec<u8>, Observed)| h.1 == Observed::Fd { cloexec: true };
    if pid != own_pid() && holds.iter().any(cloexec) {
        match process_info(pid) {
            Err(libc::ESRCH) => return Ok(None),
            Ok(info) if info.pbi_ppid as i32 == own_pid() => {
                if info.pbi_flags & PROC_FLAG_EXEC != 0 {
                    // Exec may have happened during the fd walk. Read the
                    // child's own descriptors, including new CLOEXEC ones.
                    return holds_of(pid, keep);
                }
                holds.retain(|h| !cloexec(h));
            }
            // Uncertain parentage is no reason to discard an observed hold.
            _ => {}
        }
    }
    Ok(Some(holds))
}

fn own_pid() -> i32 {
    std::process::id() as i32
}

fn command_of(pid: i32) -> String {
    let mut buf = [0u8; 2 * 16 + 1];
    // SAFETY: buffer of len bytes.
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if n > 0 {
        let s = CStr::from_bytes_until_nul(&buf).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
        if !s.is_empty() {
            return s;
        }
    }
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: buffer of len bytes.
    let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr() as *mut libc::c_void, path.len() as u32) };
    if n > 0 {
        path.truncate(n as usize);
        if let Some(name) = Path::new(std::ffi::OsStr::from_bytes(&path)).file_name() {
            return name.to_string_lossy().into_owned();
        }
    }
    format!("pid {pid}")
}

// Keep complete arguments or fall back to the process name. These limits
// apply to the optional metadata, never to the holds that block removal.
const MAX_ARGV_BYTES: usize = 16 * 1024;
const MAX_ARGS: usize = 256;
const ARGV_BUDGET: usize = 128 * 1024;

/// XNU's exec_extract_strings pads the saved path to the next pointer
/// boundary. Skipping *all* NULs would skip an empty argv[0] too, reading
/// into the environment even if the loop stops after exactly argc strings.
fn parse_argv(buf: &[u8]) -> Option<Vec<String>> {
    let (argc, bytes) = buf.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    if !(1..=MAX_ARGS).contains(&argc) {
        return None;
    }
    let end = CStr::from_bytes_until_nul(bytes)
        .ok()?
        .to_bytes_with_nul()
        .len();
    let start = end.next_multiple_of(size_of::<usize>());
    if end == 1 || bytes.get(end..start)?.iter().any(|&b| b != 0) {
        return None;
    }
    let mut rest = &bytes[start..bytes.len().min(start + MAX_ARGV_BYTES)];
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        let arg = CStr::from_bytes_until_nul(rest).ok()?;
        rest = &rest[arg.to_bytes_with_nul().len()..];
        argv.push(arg.to_string_lossy().into_owned());
    }
    if argv[0].is_empty() || argv[0].contains('=') || private_value(&argv[0]) {
        return None;
    }
    redact_argv(&mut argv);
    Some(argv)
}

// Userinfo, paths, queries and fragments can all contain credentials. Hide
// the whole argument even for multiple URLs or a URL embedded in an option.
fn private_value(arg: &str) -> bool {
    const TOKEN_PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "sk-",
        "sk_live_",
        "AKIA",
        "ASIA",
        "AIza",
        "eyJ",
    ];
    arg.contains("://")
        || arg
            .split_once('@')
            .is_some_and(|(user, _)| user.contains(':'))
        || arg.contains("-----BEGIN ")
        || arg
            .split(|c: char| c.is_whitespace() || "=:\"',".contains(c))
            .any(|word| TOKEN_PREFIXES.iter().any(|prefix| word.starts_with(prefix)))
}

/// Mask before serialization, including the session audit and stored notes.
fn redact_argv(argv: &mut [String]) {
    const CREDENTIALS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "token",
        "secret",
        "api-key",
        "api_key",
        "apikey",
        "access-key",
        "access_key",
        "private-key",
        "private_key",
        "authorization",
        "bearer",
        "cookie",
        "credential",
        "proxy-user",
    ];
    let Some((program, args)) = argv.split_first_mut() else {
        return;
    };
    let short = match program
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim_start_matches('-')
    {
        "curl" => "uUbHdFx",
        "sshpass" | "mysql" | "mysqldump" | "mariadb" => "p",
        "docker" | "podman" => "pe",
        "redis-cli" => "a",
        "sh" | "bash" | "zsh" | "ksh" | "dash" | "fish" | "csh" | "tcsh" => "c",
        _ => "",
    };
    let mut hide_next = false;
    for arg in args {
        let lower = arg.to_ascii_lowercase();
        let option = lower
            .trim_start_matches('-')
            .split(['=', ':'])
            .next()
            .unwrap_or_default();
        let sensitive = CREDENTIALS.iter().any(|key| lower.contains(key))
            || (arg.starts_with('-')
                && matches!(
                    option,
                    "auth"
                        | "pass"
                        | "pwd"
                        | "user"
                        | "key"
                        | "header"
                        | "jwt"
                        | "env"
                        | "setenv"
                        | "osetenv"
                        | "oproxycommand"
                ));
        // Short options may be bundled (-su) or have an attached value (-pVALUE).
        let short_value = arg
            .strip_prefix('-')
            .filter(|s| !s.starts_with('-'))
            .and_then(|s| s.split_once(|c: char| short.contains(c)))
            .map(|(_, value)| value);
        let inline = arg.contains(['=', ':']) || arg.contains(char::is_whitespace);
        let hide = hide_next
            || private_value(arg)
            || (!arg.starts_with('-') && arg.contains('='))
            || (sensitive && inline)
            || short_value.is_some_and(|value| !value.is_empty());
        // Even a hidden word may introduce another value, e.g. --auth Bearer VALUE.
        hide_next = short_value == Some("")
            || matches!(lower.as_str(), "basic" | "bearer")
            || (sensitive && ((!inline && arg.starts_with('-')) || arg.ends_with(':')));
        if hide {
            *arg = "[redacted]".into();
        }
    }
}

fn argv_of(pid: i32, budget: &mut usize) -> Option<Value> {
    if *budget == 0 {
        return None;
    }
    // SAFETY: sysconf takes a selector only.
    let cap = usize::try_from(unsafe { libc::sysconf(libc::_SC_ARG_MAX) }).ok()?;
    let mut buf = vec![0u8; cap];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: mib and buf live through this read, with their actual lengths.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // With a short buffer XNU can return a suffix of the strings area.
    if rc != 0 || len >= cap {
        return None;
    }
    let argv = parse_argv(&buf[..len])?;
    // Charge the actual JSON size, including escaping and replacement characters.
    *budget = budget.checked_sub(serde_json::to_vec(&argv).ok()?.len())?;
    Some(Value::from(argv))
}

/// The relevant fields of Darwin's socket_fdinfo (sys/proc_info.h). The
/// protocol union's TCP arm starts with in_sockinfo, then tcpsi_state.
#[repr(C)]
struct SocketFdInfo {
    _file: ProcFileInfo,
    _stat: libc::vinfo_stat,
    _socket_fields: [u8; 96],
    soi_kind: i32,
    _reserved: u32,
    _insi_fport: i32,
    insi_lport: i32,
    _rest_of_in_sockinfo: [u8; 72],
    tcpsi_state: i32,
    _rest_of_union: [u8; 444],
}

const _: () = assert!(std::mem::size_of::<SocketFdInfo>() == 792);

/// Best effort, only for a daemonized cwd holder. A disappeared descriptor
/// cannot undo a hold already seen by the removal guard.
fn tcp_listeners(pid: i32) -> Vec<u16> {
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;
    let Ok(Some(fds)) = descriptors(pid) else {
        return Vec::new();
    };
    let mut ports = Vec::new();
    for fd in fds
        .iter()
        .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
    {
        // SAFETY: the structure contains only integers and byte arrays.
        let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        // SAFETY: info is a full socket_fdinfo buffer.
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDSOCKETINFO,
                (&raw mut info).cast(),
                size,
            )
        };
        if n == size && info.soi_kind == SOCKINFO_TCP && info.tcpsi_state == TSI_S_LISTEN {
            let port = u16::from_be(info.insi_lport as u16);
            if port != 0 && !ports.contains(&port) {
                ports.push(port);
                if ports.len() == 3 {
                    break;
                }
            }
        }
    }
    ports.sort_unstable();
    ports
}

/// The refusal's `detail.open`. Keep every old row, grouped by PID across
/// roots. Read process metadata once per holder and put potentially long argv
/// only on its first row. Ordinary scans, including idle checks, pay no cost.
pub fn open_file_details(files: &[OpenFile], whole_session: bool) -> Vec<Value> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for file in files {
        groups.entry(file.pid).or_default().push(file);
    }
    let mut open = Vec::with_capacity(files.len());
    let mut budget = ARGV_BUDGET;
    for (pid, group) in groups {
        let ppid = process_parent(pid);
        let cwd_only = group.iter().all(|h| h.hold == Hold::Cwd && !h.root);
        for (i, h) in group.iter().enumerate() {
            let kind = match h.hold {
                Hold::Cwd if h.root => "root",
                Hold::Cwd => "cwd",
                Hold::Fd => "fd",
                Hold::Mapped => "mmap",
            };
            let mut row = json!({ "pid": pid, "ppid": ppid, "command": h.command,
                "hold": h.hold, "kind": kind, "path": h.path.to_string_lossy() });
            if h.root {
                row["root"] = json!(true);
            }
            if i == 0 {
                if let Some(argv) = argv_of(pid, &mut budget) {
                    row["argv"] = argv;
                }
                if whole_session && cwd_only && ppid == Some(1) {
                    row["tcp_ports"] = json!(tcp_listeners(pid));
                }
            }
            open.push(row);
        }
    }
    open
}

/// Every open file under `dir` (§5.11).
pub fn open_files(dir: &Path) -> Result<Vec<OpenFile>> {
    scan(&[dir])?.pop().expect("one result per dir")
}

/// Every open file under any of `dirs`, from one pass over the processes
/// (rm-followups R4); any per-directory failure is the error.
pub fn open_files_many(dirs: &[&Path]) -> Result<Vec<OpenFile>> {
    let mut out = Vec::new();
    for r in scan(dirs)? {
        out.extend(r?);
    }
    Ok(out)
}

/// The batch form: one pass over the processes for several directories.
/// The outer error is an enumeration failure; inner ones are per directory
/// (an unusable directory or an injected failure).
pub(crate) fn scan(dirs: &[&Path]) -> Result<Vec<Result<Vec<OpenFile>>>> {
    let mut results: Vec<Result<Vec<OpenFile>>> = Vec::with_capacity(dirs.len());
    let mut prefixes: Vec<Option<Vec<u8>>> = Vec::with_capacity(dirs.len());
    for d in dirs {
        if let Some(e) = crate::seams::open_files_failure(d) {
            results.push(Err(e));
            prefixes.push(None);
            continue;
        }
        match canonical_dir(d) {
            Ok(c) => {
                results.push(Ok(Vec::new()));
                prefixes.push(c);
            }
            Err(e) => {
                results.push(Err(e));
                prefixes.push(None);
            }
        }
    }
    let active: Vec<(usize, &[u8])> =
        prefixes.iter().enumerate().filter_map(|(i, p)| p.as_deref().map(|p| (i, p))).collect();
    if active.is_empty() {
        return Ok(results);
    }
    let keep = |p: &[u8]| active.iter().any(|(_, c)| is_under(p, c));
    for pid in all_pids()? {
        let Some(holds) = checked_holds(pid, &keep)? else {
            continue;
        };
        if holds.is_empty() {
            continue;
        }
        let command = command_of(pid);
        for (path, observed) in holds {
            for (i, c) in &active {
                if is_under(&path, c)
                    && let Ok(v) = &mut results[*i]
                {
                    v.push(OpenFile {
                        pid,
                        command: command.clone(),
                        path: PathBuf::from(std::ffi::OsStr::from_bytes(&path)),
                        hold: match observed {
                            Observed::Fd { .. } => Hold::Fd,
                            Observed::Mapped => Hold::Mapped,
                            Observed::Cwd | Observed::Root => Hold::Cwd,
                        },
                        root: observed == Observed::Root,
                    });
                }
            }
        }
    }
    for v in results.iter_mut().flatten() {
        v.sort_by(|a, b| {
            (a.pid, &a.path, hold_rank(a.hold), a.root).cmp(&(
                b.pid,
                &b.path,
                hold_rank(b.hold),
                b.root,
            ))
        });
        v.dedup();
    }
    Ok(results)
}

fn hold_rank(h: Hold) -> u8 {
    match h {
        Hold::Fd => 0,
        Hold::Mapped => 1,
        Hold::Cwd => 2,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use super::*;

    fn procargs(args: &[&str]) -> Vec<u8> {
        let mut buf = (args.len() as i32).to_ne_bytes().to_vec();
        // The saved path, including its NUL, is padded to a pointer boundary.
        buf.extend_from_slice(b"/bin/app\0\0\0\0\0\0\0\0");
        for arg in args {
            buf.extend_from_slice(arg.as_bytes());
            buf.push(0);
        }
        buf.extend_from_slice(b"UNRELATED=value\0");
        buf
    }

    #[test]
    fn argv_stops_before_the_environment_and_preserves_argument_boundaries() {
        let mut buf = procargs(&["app", "two words", "", "last"]);
        assert_eq!(parse_argv(&buf).unwrap(), ["app", "two words", "", "last"]);
        let truncated = buf.len() - b"\0UNRELATED=value\0".len();
        assert_eq!(parse_argv(&buf[..truncated]), None);
        assert_eq!(parse_argv(&buf[..3]), None);
        buf[..4].copy_from_slice(&(-1_i32).to_ne_bytes());
        assert_eq!(parse_argv(&buf), None);
    }

    #[test]
    fn empty_argv_zero_cannot_shift_the_environment_into_the_reply() {
        for args in [&["", "ordinary"][..], &["", "", "ordinary"], &[], &[""]] {
            assert!(parse_argv(&procargs(args)).is_none());
        }
    }

    #[test]
    fn oversized_argv_falls_back_to_the_process_name() {
        assert!(parse_argv(&procargs(&["app", &"x".repeat(65536)])).is_none());
        assert!(parse_argv(&procargs(&["app"; 1024])).is_none());
        let mut budget = ARGV_BUDGET;
        let argv = argv_of(own_pid(), &mut budget).unwrap();
        assert_eq!(ARGV_BUDGET - budget, argv.to_string().len());
        let mut left = 1;
        assert!(argv_of(own_pid(), &mut left).is_none());
        assert_eq!(left, 1);
    }

    #[test]
    fn sensitive_arguments_are_masked_before_json_or_display() {
        for args in [
            &["app", "--auth", "fixture-private"][..],
            &["app", "--access_key", "fixture-private"],
            &["app", "--pwd=fixture-private"],
            &["app", "--jwt", "fixture-private"],
            &["app", "--password", "--token", "fixture-private"],
            &["app", "--apiKey=fixture-private"],
            &["app", "Authorization:", "Bearer", "fixture-private"],
            &["env", "OTHER=fixture-private", "app"],
            &["app", "--env=NAME=fixture-private"],
            &["ssh", "-oSetEnv=NAME=fixture-private", "server"],
            &["docker", "run", "-eNAME=fixture-private", "image"],
            &["curl", "name:fixture-private@host/path"],
            &["curl", "-su", "name:fixture-private"],
            &["curl", "--proxy-user", "name:fixture-private"],
            &["curl", "-H", "X-Custom: fixture-private"],
            &["curl", "-bfixture-private"],
            &["sh", "-lc", "curl -u name:fixture-private host"],
            &[
                "app",
                "https://host/hook/fixture-private?sig=fixture-private",
            ],
            &["app", "ghp_fixture-private"],
            &["app", "--config=sk-fixture-private"],
            &["app", "https://a@host/ https://fixture-private@other/"],
            &["app", "postgres://name:fixture-private@host/db"],
        ] {
            let argv = parse_argv(&procargs(args)).unwrap();
            assert!(!json!(argv).to_string().contains("fixture-private"));
        }
        assert!(parse_argv(&procargs(&["https://user@host/", "a"])).is_none());
    }

    #[test]
    fn ordinary_ssh_arguments_are_preserved_for_forwarding_hints() {
        let ssh = [
            "/usr/bin/ssh",
            "-l",
            "user",
            "-p",
            "2222",
            "-fNL",
            "13306:task-db:3306",
            "host",
        ];
        assert_eq!(parse_argv(&procargs(&ssh)).unwrap(), ssh);
    }

    #[test]
    fn argv_redacts_credentials_before_the_refusal_is_serialized() {
        let buf = procargs(&[
            "app",
            "--password",
            "dummy",
            "--token=dummy",
            "https://dummy@host/",
        ]);
        assert_eq!(
            parse_argv(&buf).unwrap(),
            [
                "app",
                "--password",
                "[redacted]",
                "[redacted]",
                "[redacted]"
            ]
        );
        let buf = procargs(&["ssh", "-p", "2222"]);
        assert_eq!(parse_argv(&buf).unwrap(), ["ssh", "-p", "2222"]);
        let buf = procargs(&["sshpass", "-p", "dummy"]);
        assert_eq!(parse_argv(&buf).unwrap(), ["sshpass", "-p", "[redacted]"]);
        let mut argv = ["app".into(), "https://a@host/ https://b@other/".into()];
        redact_argv(&mut argv);
        assert_eq!(argv[1], "[redacted]");
    }

    #[test]
    fn only_tcp_listeners_contribute_their_local_ports() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let ports = tcp_listeners(own_pid());
        assert!(ports.contains(&addr.port()));
        assert!(!ports.contains(&client.local_addr().unwrap().port()));
    }

    #[test]
    fn refusal_keeps_legacy_rows_and_distinguishes_root_from_cwd() {
        let file: OpenFile = serde_json::from_value(json!({
            "pid": own_pid(), "command": "test", "path": "/session", "hold": "Cwd"
        }))
        .unwrap();
        let root = OpenFile {
            root: true,
            ..file.clone()
        };
        let rows = open_file_details(&[file, root], true);
        assert_eq!(rows[0]["kind"], "cwd");
        assert_eq!(rows[1]["kind"], "root");
        assert!(
            serde_json::from_value::<OpenFile>(rows[1].clone())
                .unwrap()
                .root
        );
        for row in &rows {
            assert_eq!(row["hold"], "Cwd");
            assert_eq!(row["ppid"], process_parent(own_pid()).unwrap());
        }
        assert!(rows[0]["argv"].is_array());
        assert!(rows[1].get("argv").is_none());
    }

    fn has_descriptors(pid: i32) -> bool {
        let mut fd: libc::proc_fdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&fd) as i32;
        set_errno(0);
        // SAFETY: buffer of one proc_fdinfo.
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, (&raw mut fd).cast(), size)
        };
        assert_eq!(errno(), 0);
        n > 0
    }

    /// A process in `dir` with no descriptor open.
    fn without_descriptors(dir: &Path) -> Child {
        let mut sleep = Command::new("/bin/sleep");
        sleep.arg("60").current_dir(dir);
        // SAFETY: nothing but system calls between fork and exec.
        unsafe {
            sleep.pre_exec(|| {
                for fd in 0..libc::getdtablesize() {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
        let child = sleep.spawn().unwrap();
        // The loader opens a few files of its own first.
        let deadline = Instant::now() + Duration::from_secs(20);
        while has_descriptors(child.id() as i32) {
            assert!(Instant::now() < deadline, "sleep keeps a descriptor open");
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    /// Without descriptors `PROC_PIDLISTFDS` answers 0, as a failed call does, and leaves the
    /// errno of an earlier call: EINVAL from the end of the previous process's regions, EPERM
    /// or ESRCH from a process that was skipped.
    #[test]
    fn a_process_without_descriptors_is_no_failure_and_its_cwd_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let c = dir.as_os_str().as_bytes();
        let mut child = without_descriptors(&dir);
        let pid = child.id() as i32;
        let after = [libc::EINVAL, libc::EPERM, libc::ESRCH].map(|e| {
            set_errno(e);
            (e, holds_of(pid, &|p| is_under(p, c)))
        });
        let all = open_files(&dir);
        child.kill().unwrap();
        child.wait().unwrap();

        let want = Ok(Some(vec![(c.to_vec(), Observed::Cwd)]));
        for (e, holds) in after {
            assert_eq!(holds, want, "after errno {e}");
        }
        let all = all.unwrap();
        assert!(all.iter().any(|o| o.pid == pid && o.hold == Hold::Cwd));
    }

    const SCAN_DIR: &str = "STRATA_DEPS_SCAN_DIR";

    #[test]
    #[ignore = "child of the tests that call scan_denied"]
    fn denied_scan_child() {
        if let Some(dir) = std::env::var_os(SCAN_DIR) {
            for o in open_files(Path::new(&dir)).unwrap() {
                println!("<{} {:?}>", o.pid, o.hold);
            }
        }
    }

    /// What a scan of `dir` prints in a process that the sandbox denies `what`.
    fn scan_denied(what: &str, dir: &Path) -> String {
        let out = Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(format!("(version 1)(allow default)(deny {what})"))
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--nocapture", "denied_scan_child"])
            .env(SCAN_DIR, dir)
            .output()
            .unwrap();
        format!("{out:?}")
    }

    /// libproc answers a process list it cannot read with 0, not with a negative number. An
    /// empty list would mean that nobody holds the directory.
    #[test]
    fn a_process_list_that_cannot_be_read_fails_the_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let said = scan_denied("process-info-listpids", tmp.path());
        assert!(said.contains("proc_listallpids"), "{said}");
    }

    /// EPERM about one descriptor or about the cwd hides that one hold, not the process.
    #[test]
    fn a_protected_file_does_not_hide_the_other_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (dir, protected) = (base.join("dir"), base.join("protected"));
        for d in [&dir, &protected] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("x"), b"x").unwrap();
        }
        let hold = |cwd: &Path, open: &Path| {
            let mut sleep = Command::new("/bin/sleep");
            sleep.arg("60").current_dir(cwd);
            sleep.stdin(std::fs::File::open(open.join("x")).unwrap());
            sleep.spawn().unwrap()
        };
        let mut cwd = hold(&dir, &protected);
        let mut fd = hold(&protected, &dir);
        let said = scan_denied(&format!("file-read-metadata (subpath {protected:?})"), &dir);
        for c in [&mut cwd, &mut fd] {
            c.kill().unwrap();
            c.wait().unwrap();
        }
        assert!(said.contains(&format!("<{} Cwd>", cwd.id())), "{said}");
        assert!(said.contains(&format!("<{} Fd>", fd.id())), "{said}");
    }
}
