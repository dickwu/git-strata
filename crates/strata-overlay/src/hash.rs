//! Content identity (§5.2): streaming BLAKE3 of a file or a symlink target,
//! git modes, and the race-safe read A1 → content → A2.

use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;

use strata_apfs::{Attrs, FileKind, IoSide, attrs_of, classify_io_error, open_rooted_file};
use strata_types::{BlobId, Code, RepoPath, StrataError};

use crate::Result;
use crate::fault;
use crate::overlay::{MODE_EXEC, MODE_FILE, MODE_LINK};

/// Files at least this large are hashed with rayon, one big read at a time.
const PARALLEL_MIN: u64 = 16 << 20;
/// The read size for files hashed with rayon.
const PARALLEL_CHUNK: usize = 8 << 20;

fn blob_id(h: blake3::Hash) -> BlobId {
    BlobId::try_from(h.to_hex().to_string()).expect("blake3 hex is a blob id")
}

/// BLAKE3 of an open file and the number of bytes hashed.
pub(crate) fn hash_file(f: &File, shown: &Path) -> Result<(BlobId, u64)> {
    let len = f
        .metadata()
        .map_err(|e| classify_io_error(&e, IoSide::Read, shown))?
        .len();
    let mut h = blake3::Hasher::new();
    // Review P1-10: never mmap a live workspace file. A writer truncating
    // it under the map turns the next page touch into SIGBUS and kills the
    // daemon; a short read is the race §5.2 detects with A2.
    let big = len >= PARALLEL_MIN;
    let mut buf = vec![0u8; if big { PARALLEL_CHUNK } else { 256 * 1024 }];
    let mut off = 0u64;
    loop {
        let n = match f.read_at(&mut buf, off) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(classify_io_error(&e, IoSide::Read, shown)),
        };
        if big {
            h.update_rayon(&buf[..n]);
        } else {
            h.update(&buf[..n]);
        }
        off += n as u64;
    }
    Ok((blob_id(h.finalize()), off))
}

pub(crate) fn hash_bytes(b: &[u8]) -> BlobId {
    let mut h = blake3::Hasher::new();
    if b.len() as u64 >= PARALLEL_MIN {
        h.update_rayon(b);
    } else {
        h.update(b);
    }
    blob_id(h.finalize())
}

/// git mode of a file or symlink; `None` for anything else.
pub(crate) fn git_mode(a: &Attrs) -> Option<u32> {
    match a.kind {
        FileKind::Symlink { .. } => Some(MODE_LINK),
        FileKind::File if a.mode & 0o100 != 0 => Some(MODE_EXEC),
        FileKind::File => Some(MODE_FILE),
        _ => None,
    }
}

/// setuid / setgid / sticky on a file, as octal permission text ("4755").
pub(crate) fn special_bits(a: &Attrs) -> Option<String> {
    (matches!(a.kind, FileKind::File) && a.mode & 0o7000 != 0)
        .then(|| format!("{:o}", a.mode & 0o7777))
}

pub(crate) fn is_special(k: &FileKind) -> bool {
    matches!(
        k,
        FileKind::Fifo | FileKind::Socket | FileKind::CharDevice | FileKind::BlockDevice
    )
}

/// The path is not (or no longer) an openable file of the expected shape.
pub(crate) fn is_shape_error(e: &StrataError) -> bool {
    matches!(
        e.code,
        Code::NoSuchPath | Code::IsDirectory | Code::NotFile | Code::NotDirectory
    )
}

/// An attribute-cache entry: `blob` is vouched for while the attrs are unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cached {
    pub attrs: Attrs,
    pub blob: BlobId,
}

#[derive(Clone, Debug)]
pub(crate) struct ReadOut {
    pub blob: BlobId,
    pub mode: u32,
    #[allow(dead_code)] // kept for debugging output; nothing reads it
    pub size: u64,
    /// The attrs to cache (`None` = do not cache: unstable).
    pub cache: Option<Attrs>,
    pub attrs: Attrs,
    /// Read only by the test-seams probe (`ReadProbe`).
    #[cfg_attr(not(feature = "test-seams"), allow(dead_code))]
    pub retried: bool,
    pub unstable: bool,
    pub vouched: bool,
    pub hashed: u64,
    pub files_hashed: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum Got {
    File(Box<ReadOut>),
    /// Not a file or symlink any more (removed, or a directory now).
    Gone,
    /// A FIFO, socket or device: never opened.
    Special,
}

fn content(root: &Path, path: &RepoPath, a: &Attrs) -> Result<Option<(BlobId, u64)>> {
    match &a.kind {
        FileKind::Symlink { target } => {
            let b = target.as_os_str().as_bytes();
            Ok(Some((hash_bytes(b), b.len() as u64)))
        }
        _ => match open_rooted_file(root, path) {
            Ok(f) => hash_file(&f, &root.join(path.as_str())).map(Some),
            Err(e) if is_shape_error(&e) => Ok(None),
            Err(e) => Err(e),
        },
    }
}

fn reattr(root: &Path, path: &RepoPath) -> Result<Option<Attrs>> {
    match attrs_of(root, path) {
        Ok(a) => Ok(Some(a)),
        Err(e) if is_shape_error(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read just one side of a pending conflict, using the scan's rooted
/// file/symlink reads and git modes. An unstable read cannot prove a change.
pub fn workspace_side(root: &Path, path: &RepoPath) -> Result<Option<(BlobId, u32)>> {
    let Some(attrs) = reattr(root, path)? else {
        return Ok(None);
    };
    match read_path(root, path, attrs, None)? {
        Got::File(file) if !file.unstable => Ok(Some((file.blob, file.mode))),
        Got::Gone => Ok(None),
        Got::File(_) | Got::Special => Err(StrataError::new(
            Code::Busy,
            "cannot determine a stable workspace file version",
        )),
    }
}

/// The mode bits `getattrlistbulk` leaves out: it lists a 4755 file as 755.
const UNLISTED_BITS: u32 = 0o6000;

/// `listed`, fit to be compared with the cache: attrs of the file itself
/// where the cached ones had an unlisted bit, or where the ctime says that a
/// `chmod`, which leaves the gen count alone, may have set one since.
fn with_unlisted_bits(
    root: &Path,
    path: &RepoPath,
    listed: Attrs,
    cached: &Attrs,
) -> Result<Option<Attrs>> {
    if cached.mode & UNLISTED_BITS == 0 && listed.ctime == cached.ctime {
        return Ok(Some(listed));
    }
    reattr(root, path)
}

/// §5.2: read one candidate whose first attrs are `a1`.
pub(crate) fn read_path(
    root: &Path,
    path: &RepoPath,
    a1: Attrs,
    cache: Option<&Cached>,
) -> Result<Got> {
    let a1 = match cache {
        None => a1,
        Some(c) => match with_unlisted_bits(root, path, a1, &c.attrs)? {
            Some(a) => a,
            None => return Ok(Got::Gone),
        },
    };
    if let Some(c) = cache
        && a1.unchanged_since(&c.attrs)
        && let Some(mode) = git_mode(&a1)
    {
        return Ok(Got::File(Box::new(ReadOut {
            blob: c.blob.clone(),
            mode,
            size: a1.size,
            cache: Some(a1.clone()),
            attrs: a1,
            retried: false,
            unstable: false,
            vouched: true,
            hashed: 0,
            files_hashed: 0,
        })));
    }
    fault::before_read(root, path);
    let mut a1 = a1;
    let mut retried = false;
    let (mut hashed, mut files) = (0u64, 0u64);
    loop {
        if is_special(&a1.kind) {
            return Ok(Got::Special);
        }
        let Some(mode) = git_mode(&a1) else {
            return Ok(Got::Gone);
        };
        let Some((blob, size)) = content(root, path, &a1)? else {
            // The entry changed shape between A1 and open.
            match reattr(root, path)? {
                Some(a) if !retried => {
                    a1 = a;
                    retried = true;
                    continue;
                }
                _ => return Ok(Got::Gone),
            }
        };
        hashed += size;
        files += 1;
        fault::after_hash(root, path);
        let Some(a2) = reattr(root, path)? else {
            return Ok(Got::Gone);
        };
        let out = |unstable: bool, retried: bool, cache: Option<Attrs>| {
            Got::File(Box::new(ReadOut {
                blob: blob.clone(),
                mode,
                size,
                cache,
                attrs: a2.clone(),
                retried,
                unstable,
                vouched: false,
                hashed,
                files_hashed: files,
            }))
        };
        if !a1.gen_count_known() || !a2.gen_count_known() {
            // Step 6: no gen count, no proof; read once, never cache.
            return Ok(out(true, retried, None));
        }
        if a2.unchanged_since(&a1) {
            return Ok(out(false, retried, Some(a2.clone())));
        }
        if retried {
            return Ok(out(true, true, None));
        }
        retried = true;
        a1 = a2;
    }
}

/// What one race-safe read saw (test seam, §3).
#[cfg(feature = "test-seams")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadProbe {
    pub blob: BlobId,
    pub mode: u32,
    pub retried: bool,
    pub unstable: bool,
}

/// Runs the §5.2 read on one path with an empty cache.
#[cfg(feature = "test-seams")]
pub fn read_candidate(root: &Path, path: &RepoPath) -> Result<ReadProbe> {
    let a1 = attrs_of(root, path)?;
    match read_path(root, path, a1, None)? {
        Got::File(o) => Ok(ReadProbe {
            blob: o.blob,
            mode: o.mode,
            retried: o.retried,
            unstable: o.unstable,
        }),
        Got::Gone => Err(StrataError::new(
            Code::NoSuchPath,
            format!("{} vanished while read", path.as_str()),
        )
        .with_detail(serde_json::json!({ "path": path.as_str() }))),
        Got::Special => Err(StrataError::new(
            Code::Unsupported,
            format!("{} is a special file", path.as_str()),
        )
        .with_detail(serde_json::json!({ "path": path.as_str() }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn workspace_side_tracks_modes_and_link_text_without_following_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("file");
        let path = crate::overlay::rp("file");
        assert_eq!(workspace_side(&root, &path).unwrap(), None);
        std::fs::write(&file, b"bytes").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            workspace_side(&root, &path).unwrap(),
            Some((hash_bytes(b"bytes"), MODE_EXEC))
        );
        symlink(".", root.join("link")).unwrap();
        assert_eq!(
            workspace_side(&root, &crate::overlay::rp("link")).unwrap(),
            Some((hash_bytes(b"."), MODE_LINK))
        );
        assert_eq!(
            workspace_side(&root, &crate::overlay::rp("link/file")).unwrap(),
            None
        );
    }

    fn big(dir: &Path, len: usize) -> (std::path::PathBuf, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        let p = dir.join("big.bin");
        File::create(&p).unwrap().write_all(&bytes).unwrap();
        (p, bytes)
    }

    #[test]
    fn large_files_hash_like_their_bytes() {
        let d = tempfile::tempdir().unwrap();
        let (p, bytes) = big(d.path(), (17 << 20) + 12345);
        let (id, n) = hash_file(&File::open(&p).unwrap(), &p).unwrap();
        assert_eq!(n, bytes.len() as u64);
        assert_eq!(id, hash_bytes(&bytes));
        assert_eq!(id.as_str(), blake3::hash(&bytes).to_hex().as_str());
    }

    /// Review P1-10: a file truncated while it is hashed gives a short or
    /// stale hash (A2 catches it), never SIGBUS. With the old mmap path this
    /// test process died.
    #[test]
    fn truncating_a_large_file_while_hashing_it_does_not_crash() {
        let d = tempfile::tempdir().unwrap();
        let (p, bytes) = big(d.path(), 64 << 20);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let w = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    w.set_len(0).unwrap();
                    w.set_len(bytes.len() as u64).unwrap();
                }
            });
            let t = std::time::Instant::now();
            while t.elapsed() < std::time::Duration::from_secs(3) {
                let f = File::open(&p).unwrap();
                let _ = hash_file(&f, &p);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
}
