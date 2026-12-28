//! Open files under a directory (§5.11): fds, mapped regions and cwd/root of
//! every same-uid process, through libproc.

use std::ffi::CStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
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

/// Each entry records the path, kind of hold and close-on-exec flag.
/// A scan returns `None` when the process is gone or inaccessible.
type Holds = Vec<(Vec<u8>, Hold, bool)>;

fn holds_of(pid: i32, keep: &dyn Fn(&[u8]) -> bool) -> Result<Option<Holds>> {
    let mut out = Vec::new();
    let skip = |e: i32| e == libc::ESRCH || e == libc::EPERM;

    // cwd and root directory.
    let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: buffer is a proc_vnodepathinfo.
    let n = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut vpi as *mut _ as *mut libc::c_void, size)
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
    for p in [vip_path(&vpi.pvi_cdir), vip_path(&vpi.pvi_rdir)] {
        if !p.is_empty() && keep(p) {
            out.push((p.to_vec(), Hold::Cwd, false));
        }
    }

    // File descriptors.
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
            out.push((
                p.to_vec(),
                Hold::Fd,
                info.pfi.fi_status & PROC_FP_CLEXEC != 0,
            ));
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
            out.push((p.to_vec(), Hold::Mapped, false));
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
    if pid != own_pid() && holds.iter().any(|h| h.2) {
        match process_info(pid) {
            Err(libc::ESRCH) => return Ok(None),
            Ok(info) if info.pbi_ppid as i32 == own_pid() => {
                if info.pbi_flags & PROC_FLAG_EXEC != 0 {
                    // Exec may have happened during the fd walk. Read the
                    // child's own descriptors, including new CLOEXEC ones.
                    return holds_of(pid, keep);
                }
                holds.retain(|h| !h.2);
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
        for (path, hold, _) in holds {
            for (i, c) in &active {
                if is_under(&path, c)
                    && let Ok(v) = &mut results[*i]
                {
                    v.push(OpenFile {
                        pid,
                        command: command.clone(),
                        path: PathBuf::from(std::ffi::OsStr::from_bytes(&path)),
                        hold,
                    });
                }
            }
        }
    }
    for v in results.iter_mut().flatten() {
        v.sort_by(|a, b| (a.pid, &a.path, hold_rank(a.hold)).cmp(&(b.pid, &b.path, hold_rank(b.hold))));
        v.dedup_by(|a, b| a.pid == b.pid && a.path == b.path && a.hold == b.hold);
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

        let want = Ok(Some(vec![(c.to_vec(), Hold::Cwd, false)]));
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
