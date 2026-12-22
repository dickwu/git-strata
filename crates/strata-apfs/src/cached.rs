//! `cached_size` (§5.11): how much of a file is in the page cache.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::ptr;

use crate::Result;
use crate::error::{IoSide, classify_io_error};
use crate::sys;

/// Pages asked about in one call.
const WINDOW: usize = 4096;

/// A file mapped to be asked about. No page of it is ever touched, so a file
/// that is cut short meanwhile cannot fault.
struct Mapping {
    at: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    fn new(f: &File, len: usize) -> io::Result<Mapping> {
        let (prot, fd) = (libc::PROT_READ, f.as_raw_fd());
        // SAFETY: a new mapping, at an address the kernel picks.
        let at = unsafe { libc::mmap(ptr::null_mut(), len, prot, libc::MAP_SHARED, fd, 0) };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mapping { at, len })
    }

    /// How many of its pages are in memory.
    fn resident(&self, page: usize) -> io::Result<usize> {
        let mut seen = [0 as libc::c_char; WINDOW];
        let mut found = 0;
        for from in (0..self.len).step_by(WINDOW * page) {
            let len = (WINDOW * page).min(self.len - from);
            // SAFETY: the range lies in the mapping, and `seen` has a byte for
            // each of its pages.
            let done = unsafe { libc::mincore(self.at.byte_add(from), len, seen.as_mut_ptr()) };
            if done != 0 {
                return Err(io::Error::last_os_error());
            }
            let pages = &seen[..len.div_ceil(page)];
            let resident = |p: &&libc::c_char| libc::c_int::from(**p) & libc::MINCORE_INCORE != 0;
            found += pages.iter().filter(resident).count();
        }
        Ok(found)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly what `new` mapped; nothing refers to it any more.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

/// How many bytes of the regular file `f` are in the page cache, to the page:
/// what a read gets without the disk. It neither reads the file nor changes
/// its gen count, mtime or ctime.
pub fn cached_size(f: &File) -> Result<u64> {
    // SAFETY: no pointers are involved.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let count = || {
        let size = f.metadata()?.len();
        if size == 0 {
            return Ok(0);
        }
        let len = usize::try_from(size).map_err(io::Error::other)?;
        let pages = Mapping::new(f, len)?.resident(page)?;
        Ok(size.min((pages * page) as u64))
    };
    count().map_err(|e| classify_io_error(&e, IoSide::Read, &sys::fd_path(f.as_raw_fd())))
}
