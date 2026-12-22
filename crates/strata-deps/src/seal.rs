//! §5.3: the build lock, attempts, validation, sync and sealing shared by
//! `adopt` and `build`.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use strata_apfs::{FileKind, FileMeta, RenameMode};
use strata_store::{AttemptKind, AttemptState, DepsOrigin};
use strata_types::{Code, DepsSet, DepsSetId, RepoPath, StrataError};

use crate::layout::{Layout, Staging, parent, reason, rp, unknown};
use crate::seams::{self, SyncOp};
use crate::{Ctx, Result};

/// A held build lock; dropping it closes the file and releases the flock.
pub(crate) struct BuildLock {
    _file: File,
}

const POLL_START: Duration = Duration::from_millis(50);
const POLL_MAX: Duration = Duration::from_secs(1);

/// §5.3 step 2: open (or create) `<repo>/.locks/<id>.lock` rooted at
/// `<root>/deps` and take `flock(LOCK_EX)` by polling, bounded by
/// `ctx.env.timeout`.
pub(crate) fn lock_build(ctx: &Ctx, lay: &Layout, id: &DepsSetId) -> Result<BuildLock> {
    let locks = lay.locks_rel();
    match strata_apfs::mkdir_rooted(&lay.deps, &locks, 0o755, true) {
        Ok(()) => {}
        Err(e) if e.code == Code::Exists => {
            let path = lay.deps.join(locks.as_str());
            return Err(StrataError::new(
                Code::NotDirectory,
                format!("{} is not a directory", path.display()),
            )
            .with_detail(json!({ "path": path })));
        }
        Err(e) => return Err(e),
    }
    let rel = lay.lock_rel(id);
    let file = match strata_apfs::open_rooted_file(&lay.deps, &rel) {
        Ok(f) => f,
        Err(e) if e.code == Code::NoSuchPath => {
            match strata_apfs::create_file_rooted(&lay.deps, &rel, 0o644) {
                Ok(f) => f,
                Err(e) if e.code == Code::Exists => strata_apfs::open_rooted_file(&lay.deps, &rel)?,
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let lock_path = lay.deps.join(rel.as_str());
    let start = Instant::now();
    let mut interval = POLL_START;
    let mut told = false;
    loop {
        // SAFETY: flock on a descriptor we own.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(BuildLock { _file: file });
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => {
                if !told {
                    told = true;
                    seams::build_lock_busy();
                }
            }
            _ => {
                return Err(strata_apfs::classify_io_error(
                    &err,
                    strata_apfs::IoSide::Write,
                    &lock_path,
                ));
            }
        }
        let waited = start.elapsed();
        if waited >= ctx.env.timeout {
            return Err(StrataError::new(Code::Busy, format!("build lock {} is held", lock_path.display())).with_detail(
                json!({ "reason": "build_lock_busy", "lock": lock_path, "waited": waited.as_millis() as u64 }),
            ));
        }
        std::thread::sleep(interval.min(ctx.env.timeout - waited));
        interval = (interval * 2).min(POLL_MAX);
    }
}

fn interrupted(a: u64) -> StrataError {
    unknown(
        "interrupted",
        format!("deps attempt {a} was interrupted"),
        json!({ "attempt": a }),
    )
}

/// The attempt error recorded when the repo write lock refuses for good
/// after an install: reason interrupted, the refusal in `detail.error`.
fn interrupted_by(st: &Staging, e: &StrataError) -> StrataError {
    unknown(
        "interrupted",
        format!("deps attempt {} was interrupted before its seal: {}", st.a, e.message),
        json!({ "attempt": st.a, "staging": st.dir, "error": e }),
    )
}

/// §5.3 step 3, under the build lock. `Some(set)`: already sealed.
pub(crate) fn after_lock(
    ctx: &Ctx,
    lay: &Layout,
    id: &DepsSetId,
    kind: AttemptKind,
) -> Result<Option<DepsSet>> {
    if let Some(rec) = ctx.store.deps_set(ctx.repo, id)? {
        return Ok(Some(rec.set));
    }
    for a in ctx.store.deps_attempts(Some(ctx.repo))? {
        if a.set == *id && a.state == AttemptState::Running {
            ctx.store.end_deps_attempt(
                a.id,
                AttemptState::Failed,
                &interrupted(a.id),
                SystemTime::now(),
            )?;
        }
    }
    let set_rel = rp(format!("{}/{}", ctx.repo.as_str(), id.as_str()));
    if exists(&lay.deps, &set_rel)? {
        let mut found: Option<DepsSet> = None;
        let mut f = || -> Result<()> {
            if let Some(rec) = ctx.store.deps_set(ctx.repo, id)? {
                found = Some(rec.set);
                return Ok(());
            }
            if exists(&lay.deps, &set_rel)? {
                let path = ctx.store.deps_dir(ctx.repo, id);
                return Err(orphan(&path));
            }
            Ok(())
        };
        ctx.locks.with_write(ctx.repo, &mut f)??;
        if let Some(s) = found {
            return Ok(Some(s));
        }
    }
    if kind == AttemptKind::Build {
        let builds: Vec<_> = ctx
            .store
            .deps_attempts(Some(ctx.repo))?
            .into_iter()
            .filter(|a| {
                a.set == *id && a.kind == AttemptKind::Build && a.state != AttemptState::Refused
            })
            .collect();
        if let Some(last) = builds.last()
            && last.state == AttemptState::Failed
            && std::fs::symlink_metadata(&last.staging).is_ok()
        {
            let was_interrupted = |a: &strata_store::DepsAttempt| {
                a.state == AttemptState::Failed
                    && a.error.as_ref().and_then(reason) == Some("interrupted")
            };
            let block = if !was_interrupted(last) {
                true
            } else {
                builds.len() >= 2 && was_interrupted(&builds[builds.len() - 2])
            };
            if block {
                return Err(unknown(
                    "previous_attempt",
                    format!(
                        "deps attempt {} failed; its staging {} is kept for inspection",
                        last.id,
                        last.staging.display()
                    ),
                    json!({ "attempt": last.id, "staging": last.staging, "error": last.error }),
                ));
            }
        }
    }
    Ok(None)
}

pub(crate) fn orphan(path: &Path) -> StrataError {
    unknown(
        "orphan",
        format!("{} exists without a deps set record", path.display()),
        json!({ "path": path }),
    )
}

/// Whether `rel` exists under `root` (any kind, no symlink followed).
pub(crate) fn exists(root: &Path, rel: &RepoPath) -> Result<bool> {
    match strata_apfs::attrs_of(root, rel) {
        Ok(_) => Ok(true),
        Err(e) if e.code == Code::NoSuchPath => Ok(false),
        Err(e) => Err(e),
    }
}

/// §5.3 step 4: begin the attempt and create its staging directory.
pub(crate) fn begin(ctx: &Ctx, lay: &Layout, id: &DepsSetId, kind: AttemptKind) -> Result<Staging> {
    let a = ctx
        .store
        .begin_deps_attempt(ctx.repo, id, kind, SystemTime::now())?;
    let st = Staging::new(a, ctx.store.deps_staging_dir(ctx.repo, a));
    if let Err(e) = strata_apfs::mkdir_rooted(&lay.repo_dir, &Layout::staging_rel(a), 0o755, true) {
        return Err(refuse(ctx, &st, e));
    }
    seams::after_attempt_begins();
    Ok(st)
}

/// A named refusal before install: retire the staging, then close the
/// attempt as refused. Returns `err`.
pub(crate) fn refuse(ctx: &Ctx, st: &Staging, err: StrataError) -> StrataError {
    let now = SystemTime::now();
    let retired = match std::fs::symlink_metadata(&st.dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        _ => ctx.store.retire_dir(&st.dir).is_ok(),
    };
    // Decision: a staging that could not be retired is kept and the attempt
    // closed as failed, so the scene is never left behind a refused record
    // (gc does not enter `.staging/`).
    let to = if retired {
        AttemptState::Refused
    } else {
        AttemptState::Failed
    };
    let _ = ctx.store.end_deps_attempt(st.a, to, &err, now);
    err
}

/// A failure after install started: close as failed, keep the scene.
pub(crate) fn fail(ctx: &Ctx, st: &Staging, mut err: StrataError) -> StrataError {
    // Every failed attempt names its kept scene (decision: `attempt` and
    // `staging` are added to `Unknown` details that lack them).
    if err.code == Code::Unknown
        && let Some(serde_json::Value::Object(m)) = err.detail.as_mut()
    {
        m.entry("attempt")
            .or_insert_with(|| serde_json::json!(st.a));
        m.entry("staging")
            .or_insert_with(|| serde_json::json!(st.dir));
    }
    let _ = ctx
        .store
        .end_deps_attempt(st.a, AttemptState::Failed, &err, SystemTime::now());
    err
}

/// Write `file`'s data and attributes out to the drive. `File::sync_all` is
/// not this: on macOS it is `F_FULLFSYNC`, a drive flush per call.
fn flush(file: &File, path: &Path, op: SyncOp) -> Result<()> {
    // SAFETY: fsync on a descriptor we own.
    sync_with(path, op, || unsafe { libc::fsync(file.as_raw_fd()) })
}

/// Flush `file`, then keep everything already flushed on this drive ahead of
/// any later write.
fn barrier(file: &File, path: &Path) -> Result<()> {
    // SAFETY: fcntl on a descriptor we own.
    sync_with(path, SyncOp::Barrier, || unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC)
    })
}

/// Run one sync call on `path`'s descriptor, retrying `EINTR`, and log it as
/// `op` once it succeeded.
fn sync_with(path: &Path, op: SyncOp, call: impl Fn() -> libc::c_int) -> Result<()> {
    loop {
        if call() != -1 {
            seams::synced(op);
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(strata_apfs::classify_io_error(
            &err,
            strata_apfs::IoSide::AfterWrite,
            path,
        ));
    }
}

/// Whether a symlink at `at` (repo layout) with `target` resolves lexically
/// inside the repo root.
pub(crate) fn link_stays_inside(at: &RepoPath, target: &Path) -> bool {
    use std::path::Component;
    let mut depth: i64 = at.as_str().matches('/').count() as i64;
    for c in target.components() {
        match c {
            Component::RootDir | Component::Prefix(_) => return false,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::Normal(_) => depth += 1,
        }
    }
    true
}

/// §5.3 step 5: one walk of the seal candidate `seal` (an absolute path
/// whose layout mirrors the repo) that validates every entry and flushes
/// every regular file and directory, then one `F_BARRIERFSYNC` on the
/// candidate root. A violation is `Unknown` with `detail.reason`
/// special_file, unreadable_file or symlink_escapes and `detail.path`
/// (relative to the seal).
///
/// This is fcntl(2)'s recipe: `fsync` each file, then a single barrier. The
/// barrier only keeps the rename from reaching the drive before the contents;
/// what makes a recorded set durable is the `F_FULLFSYNC` in [`seal`]. Both
/// cover only what was already flushed, so skipping an `fsync` would let a
/// power cut keep a name and lose its contents. A barrier per entry protects
/// nothing more, and on a drive without barrier support, such as an external
/// USB SSD, each costs as much as an `F_FULLFSYNC`: one large install took
/// over an hour.
pub(crate) fn validate_and_sync(seal: &Path) -> Result<()> {
    let all = |_: &Path| true;
    for item in strata_apfs::walk(seal, &all) {
        let (path, attrs) = item?;
        match &attrs.kind {
            FileKind::Dir => {
                let f = strata_apfs::open_rooted(seal, &path)?;
                flush(&f, &seal.join(path.as_str()), SyncOp::FlushDir)?;
            }
            FileKind::File => {
                let unreadable = |detail: Option<StrataError>| {
                    unknown(
                        "unreadable_file",
                        format!("{} is not readable by its owner", path.as_str()),
                        json!({ "path": path.as_str(), "error": detail }),
                    )
                };
                if attrs.mode & 0o400 == 0 {
                    return Err(unreadable(None));
                }
                let f = match strata_apfs::open_rooted(seal, &path) {
                    Ok(f) => f,
                    Err(e) => return Err(unreadable(Some(e))),
                };
                flush(&f, &seal.join(path.as_str()), SyncOp::FlushFile)?;
            }
            FileKind::Symlink { target } => {
                if !link_stays_inside(&path, target) {
                    return Err(unknown(
                        "symlink_escapes",
                        format!(
                            "symlink {} -> {} leaves the repository",
                            path.as_str(),
                            target.display()
                        ),
                        json!({ "path": path.as_str(), "target": target }),
                    ));
                }
            }
            _ => {
                return Err(unknown(
                    "special_file",
                    format!("{} is a special file", path.as_str()),
                    json!({ "path": path.as_str() }),
                ));
            }
        }
    }
    barrier(&strata_apfs::open_root(seal)?, seal)
}

/// §5.3 steps 6–7: rename `.staging/<a>/seal` to `<id>`, set the root to
/// 0555, full-sync the repo dir and record the set, all under the repo write
/// lock; then best-effort retire what is left of the staging.
///
/// `Busy` from the repo write lock: an adoption refuses (staging retired,
/// attempt refused) and returns `Busy`; a build retries until it gets the
/// lock.
pub(crate) fn seal(
    ctx: &Ctx,
    lay: &Layout,
    st: &Staging,
    set: &DepsSet,
    kind: AttemptKind,
) -> Result<DepsSet> {
    let id = &set.id;
    let origin = match kind {
        AttemptKind::Adopt => DepsOrigin::Adopt,
        AttemptKind::Build => DepsOrigin::Build,
    };
    let from = rp(format!(".staging/{}/seal", st.a));
    let to = lay.set_rel(id);
    let set_dir = ctx.store.deps_dir(ctx.repo, id);
    let mut f = || -> Result<()> {
        match strata_apfs::rename_rooted(&lay.repo_dir, &from, &to, RenameMode::Excl) {
            Ok(()) => {}
            Err(e) if e.code == Code::Exists => return Err(orphan(&set_dir)),
            Err(e) => {
                return Err(unknown(
                    "seal_failed",
                    format!("could not move the seal candidate to {}", set_dir.display()),
                    json!({ "path": set_dir, "attempt": st.a, "error": e }),
                ));
            }
        }
        let after = || -> Result<()> {
            let root = strata_apfs::open_rooted(&lay.repo_dir, &to)?;
            strata_apfs::set_file_meta(
                &root,
                &FileMeta {
                    clear_flags: false,
                    mode: Some(0o555),
                    mtime: None,
                },
            )?;
            let dir = strata_apfs::open_root(&lay.repo_dir)?;
            strata_apfs::full_fsync(&dir)?;
            seams::synced(SyncOp::Full);
            ctx.store
                .record_deps_set(set, origin, Some(st.a), SystemTime::now())
        };
        after().map_err(|e| {
            unknown(
                "seal_failed",
                format!("sealed {} but could not record it", set_dir.display()),
                json!({ "path": set_dir, "attempt": st.a, "error": e }),
            )
        })
    };
    let result = loop {
        match ctx.locks.with_write(ctx.repo, &mut f) {
            Ok(r) => break r,
            Err(busy) if kind == AttemptKind::Adopt => return Err(refuse(ctx, st, busy)),
            Err(busy) if busy.code == Code::Busy && !crate::pins_tightened(&busy) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            // Review H5 [实现时补的决定]: only `Busy` is retried. A permanent
            // refusal (`ReadOnly` `shutting_down`, …) renamed nothing: close
            // the attempt as interrupted, keep the staging (D8 lets the next
            // builder redo it once) and return the lock's error.
            Err(e) => {
                let _ = ctx.store.end_deps_attempt(
                    st.a,
                    AttemptState::Failed,
                    &interrupted_by(st, &e),
                    SystemTime::now(),
                );
                return Err(e);
            }
        }
    };
    if let Err(e) = result {
        return Err(fail(ctx, st, e));
    }
    let _ = ctx.store.retire_dir(&st.dir);
    Ok(set.clone())
}

/// The parent of `p` created under `root` (if `p` has one).
pub(crate) fn mkdir_parent(root: &Path, p: &RepoPath) -> Result<()> {
    match parent(p) {
        Some(par) => strata_apfs::mkdir_rooted(root, &par, 0o755, true),
        None => Ok(()),
    }
}

/// §5.6 step 1: the empty deps set (no `deps_dirs`), created and recorded
/// under the repo write lock. No build lock, attempt or staging.
pub(crate) fn seal_empty(ctx: &Ctx) -> Result<DepsSet> {
    let h = crate::empty_inputs_hash();
    let id = crate::set_id(&h, &crate::platform(), "", &crate::DepsConfigKey::empty());
    if let Some(rec) = ctx.store.deps_set(ctx.repo, &id)? {
        return Ok(rec.set);
    }
    let lay = Layout::of(ctx);
    let set = DepsSet {
        id: id.clone(),
        repo: ctx.repo.clone(),
        inputs_hash: h,
        platform: crate::platform(),
        toolchain: String::new(),
        dirs: Vec::new(),
    };
    let set_dir = ctx.store.deps_dir(ctx.repo, &id);
    let rel = rp(format!("{}/{}", ctx.repo.as_str(), id.as_str()));
    let mut found: Option<DepsSet> = None;
    let mut f = || -> Result<()> {
        if let Some(rec) = ctx.store.deps_set(ctx.repo, &id)? {
            found = Some(rec.set);
            return Ok(());
        }
        match strata_apfs::attrs_of(&lay.deps, &rel) {
            Err(e) if matches!(e.code, Code::NoSuchPath) => {
                strata_apfs::mkdir_rooted(&lay.deps, &rel, 0o755, true)?
            }
            Err(e) => return Err(e),
            Ok(a) if a.kind == FileKind::Dir => {
                let mut entries = strata_apfs::list_dir(&lay.deps, Some(&rel));
                if entries.next().is_some() {
                    return Err(orphan(&set_dir));
                }
            }
            Ok(_) => return Err(orphan(&set_dir)),
        }
        let after = || -> Result<()> {
            let root = strata_apfs::open_rooted(&lay.repo_dir, &lay.set_rel(&id))?;
            strata_apfs::set_file_meta(
                &root,
                &FileMeta {
                    clear_flags: false,
                    mode: Some(0o555),
                    mtime: None,
                },
            )?;
            let dir = strata_apfs::open_root(&lay.repo_dir)?;
            strata_apfs::full_fsync(&dir)?;
            seams::synced(SyncOp::Full);
            ctx.store
                .record_deps_set(&set, DepsOrigin::Empty, None, SystemTime::now())
        };
        after().map_err(|e| {
            unknown(
                "seal_failed",
                format!("created {} but could not record it", set_dir.display()),
                json!({ "path": set_dir, "error": e }),
            )
        })
    };
    ctx.locks.with_write(ctx.repo, &mut f)??;
    Ok(found.unwrap_or(set))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::process::Command;
    use std::{fs, ptr};

    use super::*;
    use crate::seams::test_seams;

    /// A temp dir and the canonical path of an empty candidate in it.
    fn candidate() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let seal = fs::canonicalize(t.path()).unwrap().join("seal");
        fs::create_dir(&seal).unwrap();
        (t, seal)
    }

    /// Write `n` files and a `.bin` link into `seal`, and return the files
    /// still open: closing one would let the kernel start writing it back.
    fn install(seal: &Path, n: usize) -> Vec<(File, PathBuf, Vec<u8>)> {
        let modules = seal.join("node_modules");
        fs::create_dir_all(modules.join(".bin")).unwrap();
        symlink("../p0/f0.js", modules.join(".bin/p0")).unwrap();
        (0..n)
            .map(|i| {
                let dir = modules.join(format!("p{}", i % 8));
                fs::create_dir_all(&dir).unwrap();
                let path = dir.join(format!("f{i}.js"));
                let bytes = vec![b'a' + (i % 26) as u8; 8192];
                let mut file = File::create_new(&path).unwrap();
                file.write_all(&bytes).unwrap();
                (file, path, bytes)
            })
            .collect()
    }

    /// `install` with files the kernel has not all written out yet: a tree
    /// that is clean already would pass whatever the code under test does.
    fn install_dirty(seal: &Path) -> Vec<(File, PathBuf, Vec<u8>)> {
        let files = install(seal, 40);
        assert!(files.iter().any(|(f, ..)| is_dirty(f)), "nothing is dirty");
        files
    }

    /// Whether the kernel still holds data of `file` it has not written out.
    fn is_dirty(file: &File) -> bool {
        const MODIFIED: i32 = libc::MINCORE_MODIFIED | libc::MINCORE_MODIFIED_OTHER;
        let len = file.metadata().unwrap().len() as usize;
        // SAFETY: a read-only mapping of a file this test owns, unmapped here;
        // `state` has at least one byte per page.
        unsafe {
            let map = libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            );
            assert_ne!(map, libc::MAP_FAILED);
            let mut state: Vec<libc::c_char> = vec![0; len.div_ceil(4096)];
            assert_eq!(libc::mincore(map, len, state.as_mut_ptr()), 0);
            assert_eq!(libc::munmap(map, len), 0);
            state.iter().any(|s| i32::from(*s) & MODIFIED != 0)
        }
    }

    /// A barrier can cost a full drive flush, so a candidate gets one however
    /// many entries it has, after every entry was flushed.
    #[test]
    fn a_candidate_of_any_size_gets_one_barrier() {
        for (files, dirs) in [(0, 2), (1, 3), (300, 10)] {
            let (_t, seal) = candidate();
            drop(install(&seal, files));
            test_seams::reset();
            validate_and_sync(&seal).unwrap();
            let log = test_seams::sync_log();
            let count = |op| log.iter().filter(|o| **o == op).count();
            assert_eq!(count(SyncOp::Barrier), 1, "{files} files");
            assert_eq!(log.last(), Some(&SyncOp::Barrier), "{files} files");
            assert_eq!(count(SyncOp::FlushFile), files);
            assert_eq!(count(SyncOp::FlushDir), dirs);
        }
    }

    /// The barrier covers only what was already written out: a file left
    /// dirty would keep its name through a power cut and lose its contents.
    #[test]
    fn no_file_is_left_dirty() {
        let (_t, seal) = candidate();
        let files = install_dirty(&seal);
        validate_and_sync(&seal).unwrap();
        for (file, path, _) in &files {
            assert!(!is_dirty(file), "{} is still dirty", path.display());
        }
    }

    #[test]
    fn a_refused_candidate_names_its_entry_and_gets_no_barrier() {
        type Spoil = fn(&Path);
        let cases: [(&str, Spoil); 4] = [
            ("special_file", |p| {
                assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
            }),
            ("unreadable_file", |p| {
                fs::write(p, b"x").unwrap();
                fs::set_permissions(p, fs::Permissions::from_mode(0o200)).unwrap();
            }),
            ("symlink_escapes", |p| symlink("/etc/hosts", p).unwrap()),
            ("symlink_escapes", |p| symlink("../../../x", p).unwrap()),
        ];
        for (want, spoil) in cases {
            let (_t, seal) = candidate();
            drop(install(&seal, 3));
            spoil(&seal.join("node_modules/zz"));
            test_seams::reset();
            let e = validate_and_sync(&seal).unwrap_err();
            assert_eq!(e.code, Code::Unknown, "{e:?}");
            assert_eq!(reason(&e), Some(want), "{e:?}");
            assert_eq!(e.detail.as_ref().unwrap()["path"], "node_modules/zz");
            assert!(!test_seams::sync_log().contains(&SyncOp::Barrier), "{want}");
        }
    }

    fn run(cmd: &mut Command) {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{cmd:?}: {out:?}");
    }

    /// A disk image attached at `.0`, detached on drop.
    struct Attached(PathBuf);

    impl Attached {
        fn new(image: &Path, at: PathBuf) -> Attached {
            fs::create_dir(&at).unwrap();
            run(Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-mountpoint"])
                .arg(&at)
                .arg(image));
            Attached(at)
        }
    }

    impl Drop for Attached {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-quiet", "-force"])
                .arg(&self.0)
                .status();
        }
    }

    /// The kernel has handed the drive the whole candidate, names included,
    /// by the time `validate_and_sync` returns: a copy of the disk image under
    /// it, taken at that moment, mounts with everything intact. What a drive
    /// loses from its own cache in a power cut is not covered here; that is
    /// what the `F_FULLFSYNC` in `seal` is for.
    #[test]
    #[ignore = "needs an hdiutil disk image"]
    fn a_synced_candidate_has_reached_the_drive() {
        let t = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        let (image, copy) = (root.join("live.dmg"), root.join("copy.dmg"));
        run(Command::new("hdiutil")
            .args(["create", "-size", "48m", "-fs", "APFS", "-layout", "NONE"])
            .arg(&image));
        let live = Attached::new(&image, root.join("live"));
        let seal = live.0.join("seal");
        let files = install_dirty(&seal);
        validate_and_sync(&seal).unwrap();
        strata_apfs::clone_file(&image, &copy).unwrap();
        let files: Vec<_> = files.into_iter().map(|(_, path, b)| (path, b)).collect();
        let live_at = live.0.clone();
        drop(live);

        let after = Attached::new(&copy, root.join("copy"));
        for (path, bytes) in &files {
            let path = after.0.join(path.strip_prefix(&live_at).unwrap());
            assert!(fs::read(&path).unwrap() == *bytes, "{}", path.display());
        }
        let link = after.0.join("seal/node_modules/.bin/p0");
        assert_eq!(fs::read_link(link).unwrap(), Path::new("../p0/f0.js"));
    }
}
