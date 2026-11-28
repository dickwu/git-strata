//! launchd socket activation. A plist with `Sockets` → `Listener` makes
//! launchd create and listen on the daemon socket and keep it open while the
//! daemon restarts, so a client that connects during a restart waits in the
//! backlog instead of getting `ENOENT` / `ECONNREFUSED`. The daemon asks for
//! it once with `launch_activate_socket(3)` and falls back to binding the
//! socket itself when there is none (a manual run, tests, an older plist).
//!
//! A socket launchd owns is never unlinked or re-created by the daemon:
//! deleting the file would leave launchd listening on a path nobody can
//! reach.

use std::ffi::{CString, c_char, c_int};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The `Sockets` key in the plist that names the daemon socket.
pub const SOCKET_NAME: &str = "Listener";

unsafe extern "C" {
    fn launch_activate_socket(name: *const c_char, fds: *mut *mut c_int, cnt: *mut usize) -> c_int;
}

/// The listener launchd handed over, asked for once per process (a second
/// `launch_activate_socket` call answers `EALREADY`). Everyone else gets a
/// `dup` of it: the file description, and with it launchd's backlog, is shared.
static ACTIVATED: OnceLock<Option<UnixListener>> = OnceLock::new();
static ADOPTED: AtomicBool = AtomicBool::new(false);

/// `launch_activate_socket(name)`: the descriptors launchd listens on for
/// that plist entry, or none when this process was not started with one
/// (`ESRCH`, `ENOENT`, `EALREADY`, and the test build, which never calls it).
fn fetch() -> Vec<RawFd> {
    if strata_types::TEST_SEAMS {
        return Vec::new();
    }
    let name = CString::new(SOCKET_NAME).expect("no NUL in the socket name");
    let (mut fds, mut count): (*mut c_int, usize) = (std::ptr::null_mut(), 0);
    // SAFETY: both out-pointers are valid for the call; on success `fds`
    // points at `count` descriptors in a malloc'd array that we free below.
    let rc = unsafe { launch_activate_socket(name.as_ptr(), &mut fds, &mut count) };
    if rc != 0 || fds.is_null() {
        return Vec::new();
    }
    // SAFETY: the array holds `count` ints and is ours to free.
    let out = unsafe { std::slice::from_raw_parts(fds, count) }.to_vec();
    unsafe { libc::free(fds.cast()) };
    out
}

/// The first descriptor as a listener; the others (a plist listing several
/// addresses) are closed.
fn adopt(fds: Vec<RawFd>) -> Option<UnixListener> {
    // SAFETY: launchd transferred these descriptors to this process. All of
    // them are taken before the first is used, so the rest close on drop.
    let mut owned: Vec<OwnedFd> = fds
        .into_iter()
        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
        .collect();
    if owned.is_empty() {
        return None;
    }
    let first = owned.remove(0);
    Some(UnixListener::from(first))
}

/// Whether `listener` is bound to `socket`: the same directory (after
/// resolving links) and file name.
fn is_at(listener: &UnixListener, socket: &Path) -> bool {
    let Some(bound) = listener
        .local_addr()
        .ok()
        .and_then(|a| a.as_pathname().map(Path::to_path_buf))
    else {
        return false;
    };
    let split = |p: &Path| {
        let dir = std::fs::canonicalize(p.parent()?).ok()?;
        Some(dir.join(p.file_name()?))
    };
    matches!((split(&bound), split(socket)), (Some(a), Some(b)) if a == b)
}

/// A listener on `socket` that launchd owns, when it handed one over for
/// exactly this path. Remembers that the socket is launchd's.
pub fn activated(socket: &Path) -> Option<UnixListener> {
    let slot = ACTIVATED.get_or_init(|| adopt(fetch()));
    let listener = slot.as_ref().filter(|l| is_at(l, socket))?.try_clone().ok()?;
    ADOPTED.store(true, Ordering::SeqCst);
    Some(listener)
}

/// Whether this process took its socket from launchd.
pub fn owns_socket() -> bool {
    ADOPTED.load(Ordering::SeqCst)
}

/// Remove the socket file when the daemon made it. launchd's stays, so the
/// next daemon (and every client waiting in the backlog) finds it.
pub fn unlink(socket: &Path) {
    if !owns_socket() {
        let _ = std::fs::remove_file(socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd;

    fn tmp() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("strata-ls").tempdir().unwrap()
    }

    #[test]
    fn adopt_takes_the_first_descriptor_and_closes_the_rest() {
        let dir = tmp();
        let a = UnixListener::bind(dir.path().join("a.sock")).unwrap();
        let b = UnixListener::bind(dir.path().join("b.sock")).unwrap();
        let (fa, fb) = (a.into_raw_fd(), b.into_raw_fd());
        let got = adopt(vec![fa, fb]).expect("one listener");
        assert!(is_at(&got, &dir.path().join("a.sock")));
        // The second descriptor was closed by `adopt`.
        assert_eq!(unsafe { libc::fcntl(fb, libc::F_GETFD) }, -1);
        assert!(adopt(Vec::new()).is_none());
    }

    #[test]
    fn a_listener_matches_only_its_own_path_through_links() {
        let dir = tmp();
        let real = dir.path().canonicalize().unwrap();
        let l = UnixListener::bind(real.join("d.sock")).unwrap();
        assert!(is_at(&l, &real.join("d.sock")));
        assert!(!is_at(&l, &real.join("other.sock")));
        assert!(!is_at(&l, Path::new("/no/such/dir/d.sock")));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(is_at(&l, &link.join("d.sock")), "a linked parent is the same directory");
    }

    #[test]
    fn a_clone_shares_the_backlog_with_the_original() {
        let dir = tmp();
        let path = dir.path().canonicalize().unwrap().join("e.sock");
        let l = UnixListener::bind(&path).unwrap();
        let dup = l.try_clone().unwrap();
        drop(l);
        let client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let (server, _) = dup.accept().unwrap();
        drop((client, server));
    }

    #[test]
    fn without_launchd_there_is_no_activation_and_nothing_is_adopted() {
        let dir = tmp();
        assert!(fetch().is_empty());
        assert!(activated(&dir.path().join("x.sock")).is_none());
        assert!(!owns_socket());
        let file = dir.path().join("y.sock");
        std::fs::write(&file, b"").unwrap();
        unlink(&file);
        assert!(!file.exists(), "a socket the daemon made is removed");
    }
}
