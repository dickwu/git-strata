//! Small state files the CLI and the app rewrite or revoke (the launch
//! gate's markers, the app's registration stamp). Codex l2r2 #1: none of
//! them is ever written through a symlink or a second hard link, so
//! whatever sits at their path keeps its bytes.
//!
//! - [`write_atomic`] replaces the path: a fresh temp file beside it
//!   (`O_CREAT|O_EXCL|O_NOFOLLOW`), fsync, `rename`. A rename swaps the
//!   name, never a symlink's or hard link's target.
//! - [`truncate_sole`] and [`revoke_mode`] change a file in place only
//!   through a descriptor opened with `O_NOFOLLOW` whose `fstat` shows a
//!   regular file this user owns with no other hard link.

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with a file holding `body` and permission bits `mode`
/// (set explicitly, not left to the umask). `sync_dir` also fsyncs the
/// directory so the rename survives a crash.
pub fn write_atomic(path: &Path, body: &[u8], mode: u32, sync_dir: bool) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "the path has no file name"))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = dir.join(tmp_name);
    let mut created = false;
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        created = true;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.write_all(body)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        created = false;
        if sync_dir {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    })();
    if created {
        // Only a temp file this call created; never whatever was there.
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// A regular file (not a symlink, FIFO or directory) this user owns, with
/// no other hard link: changing it in place changes nothing else.
pub fn is_sole_owned(meta: &Metadata) -> bool {
    // SAFETY: getuid has no failure mode.
    let uid = unsafe { libc::getuid() };
    meta.file_type().is_file() && meta.nlink() == 1 && meta.uid() == uid
}

/// Open `path` for an in-place change or read, refusing a symlink at the
/// path (`O_NOFOLLOW`) and anything [`is_sole_owned`] rejects. The check
/// runs on the opened descriptor, so a swap after the open cannot redirect
/// the change.
pub fn open_sole(path: &Path, write: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(!write)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !is_sole_owned(&file.metadata()?) {
        return Err(io::Error::other(
            "not a singly linked regular file this user owns",
        ));
    }
    Ok(file)
}

/// Empty `path` in place, only through [`open_sole`].
pub fn truncate_sole(path: &Path) -> io::Result<()> {
    let file = open_sole(path, true)?;
    file.set_len(0)?;
    file.sync_all()
}

/// Clear every permission bit of `path` (`fchmod 0`, through
/// [`open_sole`]). A chmod needs neither write access to the file nor to
/// its directory, so it still works where unlink, rename and truncation
/// were refused; the file then no longer reads, and [`read_revocable`]
/// never accepts it.
pub fn revoke_mode(path: &Path) -> io::Result<()> {
    open_sole(path, false)?.set_permissions(Permissions::from_mode(0))
}

/// Read `path` only while this process could still revoke it: a
/// singly linked regular file this user owns ([`open_sole`]), whose
/// permission bits are exactly `mode` (what [`write_atomic`] set; a
/// [`revoke_mode`]d file never matches), on a writable file system.
pub fn read_revocable(path: &Path, mode: u32) -> io::Result<String> {
    let mut file = open_sole(path, false)?;
    let meta = file.metadata()?;
    if meta.mode() & 0o7777 != mode {
        return Err(io::Error::other("the file's mode was changed"));
    }
    if read_only_fs(&file)? {
        return Err(io::Error::other("the file system is read-only"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

fn read_only_fs(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: statvfs is plain data; fstatvfs only writes into it.
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid open descriptor and a valid out-pointer.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut buf) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf.f_flag & libc::ST_RDONLY != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "precious\n").unwrap();
        (dir, victim)
    }

    #[test]
    fn write_atomic_replaces_a_symlink_and_leaves_its_target() {
        let (dir, victim) = setup();
        let path = dir.path().join("marker");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        write_atomic(&path, b"new", 0o600, true).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2, "no temp file");
    }

    #[test]
    fn write_atomic_replaces_a_hard_link_and_leaves_the_other_name() {
        let (dir, victim) = setup();
        let path = dir.path().join("marker");
        fs::hard_link(&victim, &path).unwrap();
        write_atomic(&path, b"new", 0o600, false).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::metadata(&victim).unwrap().nlink(), 1);
    }

    #[test]
    fn in_place_changes_refuse_a_symlink_or_a_hard_link() {
        let (dir, victim) = setup();
        let link = dir.path().join("link");
        let hard = dir.path().join("hard");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        fs::hard_link(&victim, &hard).unwrap();
        let before = fs::metadata(&victim).unwrap().mode();
        for path in [&link, &hard] {
            truncate_sole(path).unwrap_err();
            revoke_mode(path).unwrap_err();
            read_revocable(path, before & 0o7777).unwrap_err();
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious\n");
        assert_eq!(fs::metadata(&victim).unwrap().mode(), before);
    }

    #[test]
    fn a_sole_file_is_truncated_revoked_and_then_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stamp");
        write_atomic(&path, b"body", 0o600, false).unwrap();
        assert_eq!(read_revocable(&path, 0o600).unwrap(), "body");
        read_revocable(&path, 0o644).unwrap_err();
        truncate_sole(&path).unwrap();
        assert_eq!(read_revocable(&path, 0o600).unwrap(), "");
        write_atomic(&path, b"body", 0o600, false).unwrap();
        revoke_mode(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0);
        read_revocable(&path, 0o600).unwrap_err();
        // Even made readable again by hand, it is not the mode written.
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        read_revocable(&path, 0o600).unwrap_err();
    }
}
