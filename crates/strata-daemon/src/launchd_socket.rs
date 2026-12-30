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

/// The path `listener` reports as its own address, if it has one.
fn bound_path(listener: &UnixListener) -> Option<std::path::PathBuf> {
    listener
        .local_addr()
        .ok()
        .and_then(|a| a.as_pathname().map(Path::to_path_buf))
}

/// Whether `listener` is bound to `socket`: the same directory (after
/// resolving links) and file name.
#[cfg(test)]
fn is_at(listener: &UnixListener, socket: &Path) -> bool {
    bound_path(listener).is_some_and(|bound| same_path(&bound, socket))
}

fn same_path(bound: &Path, socket: &Path) -> bool {
    let split = |p: &Path| {
        let dir = std::fs::canonicalize(p.parent()?).ok()?;
        Some(dir.join(p.file_name()?))
    };
    matches!((split(bound), split(socket)), (Some(a), Some(b)) if a == b)
}

/// launchd binds a `Sockets` entry in its own private directory,
/// `/var/run/com.apple.launchd.<random>/<name>`, and only then puts the file
/// at `SockPathName`. The listener it hands over reports that private path
/// (seen on macOS 27 with a real per-user launchd), so a path match alone
/// would reject launchd's own socket.
fn in_launchd_private_dir(bound: &Path) -> bool {
    let Some(dir) = bound.parent().and_then(Path::file_name).and_then(|n| n.to_str()) else {
        return false;
    };
    let run = bound.parent().and_then(Path::parent);
    dir.starts_with("com.apple.launchd.")
        && matches!(run, Some(r) if r == Path::new("/var/run") || r == Path::new("/private/var/run"))
}

/// Whether a listener launchd handed over under [`SOCKET_NAME`] is the
/// daemon socket: bound at `socket` itself, or at launchd's private path.
/// A listener bound at any other path is not adopted.
fn accepts(bound: Option<&Path>, socket: &Path) -> bool {
    bound.is_some_and(|b| in_launchd_private_dir(b) || same_path(b, socket))
}

/// A listener on `socket` that launchd owns, when it handed one over for
/// this path (or from its private directory). Remembers that the socket is
/// launchd's, so the daemon never removes or re-creates the file.
pub fn activated(socket: &Path) -> Option<UnixListener> {
    let slot = ACTIVATED.get_or_init(|| adopt(fetch()));
    let listener = slot
        .as_ref()
        .filter(|l| accepts(bound_path(l).as_deref(), socket))?
        .try_clone()
        .ok()?;
    ADOPTED.store(true, Ordering::SeqCst);
    Some(listener)
}

/// Whether this process took its socket from launchd.
pub fn owns_socket() -> bool {
    ADOPTED.load(Ordering::SeqCst)
}

/// Remove the socket file when the daemon made it. launchd's stays (on stop
/// and on every other exit), so the next daemon, and every client waiting in
/// the backlog or connecting to have launchd start one, finds it.
pub fn unlink(socket: &Path) {
    if !owns_socket() {
        let _ = std::fs::remove_file(socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Read};
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    fn tmp() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("strata-ls").tempdir().unwrap()
    }

    #[test]
    fn adopt_takes_the_first_descriptor_and_closes_the_rest() {
        let dir = tmp();
        let a = UnixListener::bind(dir.path().join("a.sock")).unwrap();
        let (b, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let got = adopt(vec![a.into_raw_fd(), b.into_raw_fd()]).expect("one listener");
        assert!(is_at(&got, &dir.path().join("a.sock")));
        // EOF observes this socket even if a sibling reuses its descriptor
        // number or briefly inherits a copy between fork and exec.
        crate::test_support::snap::until("adopt did not close the extra socket", || {
            match peer.read(&mut [0]) {
                Ok(0) => true,
                Err(e) if e.kind() == ErrorKind::WouldBlock => false,
                other => panic!("expected EOF on the extra socket, got {other:?}"),
            }
        });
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
    fn launchds_private_path_is_accepted_for_the_daemon_socket() {
        let dir = tmp();
        let socket = dir.path().join("daemon.sock");
        for private in [
            "/var/run/com.apple.launchd.yT4PCkYF2v/Listener",
            "/private/var/run/com.apple.launchd.AbC123/Listener",
        ] {
            assert!(accepts(Some(Path::new(private)), &socket), "{private}");
        }
        for other in [
            "/var/run/other.dir/Listener",
            "/tmp/com.apple.launchd.x/Listener",
            "/var/run/com.apple.launchd.x/sub/Listener",
            "/var/run/com.apple.launchdX/Listener",
        ] {
            assert!(!accepts(Some(Path::new(other)), &socket), "{other}");
        }
        assert!(!accepts(None, &socket), "an unnamed socket is not adopted");
    }

    #[test]
    fn a_listener_bound_at_a_different_path_is_not_adopted() {
        let dir = tmp();
        let real = dir.path().canonicalize().unwrap();
        let elsewhere = UnixListener::bind(real.join("elsewhere.sock")).unwrap();
        let socket = real.join("daemon.sock");
        assert!(!accepts(bound_path(&elsewhere).as_deref(), &socket));
        let here = UnixListener::bind(&socket).unwrap();
        assert!(accepts(bound_path(&here).as_deref(), &socket));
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
