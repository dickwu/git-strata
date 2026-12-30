//! Project memory for tracked repositories. Identity, scope and local editions.

mod edition;
pub mod format;
mod pending;
pub mod retention;
mod scope;
pub mod vault;
#[cfg(not(feature = "test-seams"))]
pub(crate) mod worker;
#[cfg(feature = "test-seams")]
pub mod worker;

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::SystemTime;

use strata_gitio::Git;
use strata_session::catalog::content_hash;
use strata_types::{RepoId, RepoName};

use crate::catalog::Catalog;
use crate::startup::Core;

pub use scope::{Selection, read, select};

/// The key identifies a common-directory path. The guard can veto use of
/// that key, but can never link it to a different path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    key: String,
    guard: DirectoryGuard,
}

impl Binding {
    pub(crate) fn capture(git: &Git) -> Option<Self> {
        Some(Self {
            key: repo_key(&git.repo_id()),
            guard: DirectoryGuard::read(git.common_dir())?,
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Reopen through the daemon's Git opener, including its fixture policy.
    /// A gitfile can now lead elsewhere even if the old common dir survives.
    fn checked<'a>(core: &Core, catalog: &'a Catalog, name: &RepoName) -> Option<&'a Self> {
        let binding = catalog.gits.binding(name)?;
        let git = catalog.gits.get(name)?;
        let path = &catalog.config.repos.get(name)?.path;
        crate::startup::check_realpath(name, path).ok()?;
        let live = (core.open_git)(path).ok()?;
        (live.repo_id() == git.repo_id()
            && DirectoryGuard::read(live.common_dir())? == binding.guard)
            .then_some(binding)
    }
}

fn repo_key(id: &RepoId) -> String {
    framed_hash(&[b"memory.repo.v1", id.get().as_os_str().as_bytes()])
}

fn framed_hash(fields: &[&[u8]]) -> String {
    let mut input = Vec::new();
    for field in fields {
        input.extend_from_slice(&(field.len() as u64).to_be_bytes());
        input.extend_from_slice(field);
    }
    content_hash(&input)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirectoryGuard {
    volume: [u8; 16],
    file_id: u64,
    birth: SystemTime,
}

impl DirectoryGuard {
    fn read(path: &Path) -> Option<Self> {
        let dir = strata_apfs::open_root(path).ok()?;
        Self::from_dir(&dir)
    }

    fn from_dir(dir: &File) -> Option<Self> {
        let metadata = dir.metadata().ok()?;
        let file_id = metadata.ino();
        let birth = metadata.created().ok()?;
        if file_id == 0 || birth == SystemTime::UNIX_EPOCH {
            return None;
        }
        Some(Self {
            volume: volume_uuid(dir)?,
            file_id,
            birth,
        })
    }
}

/// A device number can change across mounts. Read the volume UUID from
/// the same open directory as the file ID and birth time.
fn volume_uuid(dir: &File) -> Option<[u8; 16]> {
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // Darwin returns a native u32 length (including itself) and uuid_t.
    let mut bytes = [0u8; 4 + 16];
    // SAFETY: the descriptor, request and writable buffer live for the call.
    let rc = unsafe {
        libc::fgetattrlist(
            dir.as_raw_fd(),
            (&mut attrs as *mut libc::attrlist).cast(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            0,
        )
    };
    if rc != 0 || u32::from_ne_bytes(bytes[..4].try_into().ok()?) as usize != bytes.len() {
        return None;
    }
    let uuid: [u8; 16] = bytes[4..].try_into().ok()?;
    (uuid != [0; 16]).then_some(uuid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn keys_frame_raw_path_bytes_without_folding_or_lossy_conversion() {
        let key = |bytes: &[u8]| repo_key(&RepoId::new(OsStr::from_bytes(bytes).into()));
        assert_ne!(key(b"/a"), key(b"/A"));
        assert_ne!(key(b"/\xff"), key(b"/\xfe"));
        assert_eq!(
            key(b"/\xff"),
            content_hash(b"\0\0\0\0\0\0\0\x0ememory.repo.v1\0\0\0\0\0\0\0\x02/\xff")
        );
    }
}
