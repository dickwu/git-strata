//! Seed files (§5.3): which configured seeds a workspace gets, and copying
//! them under the workspace root without following symlinks.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::{Attrs, FileKind, IoSide, classify_io_error};
use strata_gitio::Git;
use strata_types::{Code, RepoConfig, RepoPath, StrataError, TreeOid};

use crate::Result;
use crate::sys::{lstat, rp};

/// A seed that `seed_plan` accepted: the source's lstat, plus the link
/// target read by `attrs_of` when the source is a symlink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedSource {
    pub path: RepoPath,
    /// Absolute path in the main checkout.
    pub source: PathBuf,
    /// The link target when the source is a symlink; always UTF-8.
    pub link: Option<PathBuf>,
    pub size: u64,
    pub source_mtime: SystemTime,
}

/// One copied seed (one store `SeedRow`). Provenance and times, never content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedRecord {
    pub path: RepoPath,
    pub source: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PathBuf>,
    pub size: u64,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub source_mtime: SystemTime,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub copied: SystemTime,
}

impl From<&SeedRecord> for strata_store::SeedRow {
    fn from(r: &SeedRecord) -> Self {
        strata_store::SeedRow {
            path: r.path.clone(),
            source: r.source.clone(),
            link: r.link.clone(),
            size: r.size,
            source_mtime: r.source_mtime,
            copied: r.copied,
        }
    }
}

/// Decide, against base generation directory `base` (of tree `tree`),
/// which seed entries of `cfg` are copied from main checkout `main`. Read
/// only. Explicit entries that fail a rule are refused; candidates are
/// skipped silently.
pub fn seed_plan(
    cfg: &RepoConfig,
    git: &Git,
    main: &Path,
    base: &Path,
    tree: &TreeOid,
) -> Result<Vec<SeedSource>> {
    Ok(plan(cfg, git, main, base, tree, false)?
        .into_iter()
        .map(|(path, attrs)| {
            let link = match attrs.kind {
                FileKind::Symlink { target } => Some(target),
                _ => None,
            };
            SeedSource {
                source: main.join(path.as_str()),
                path,
                link,
                size: attrs.size,
                source_mtime: attrs.mtime,
            }
        })
        .collect())
}

fn plan(
    cfg: &RepoConfig,
    git: &Git,
    main: &Path,
    base: &Path,
    tree: &TreeOid,
    checks: bool,
) -> Result<Vec<(RepoPath, Attrs)>> {
    let (entries, explicit) = cfg.seed_files();
    let case_sensitive = strata_apfs::volume_caps(base)?.case_sensitive;
    let key = |p: &RepoPath| if case_sensitive { p.as_str().to_string() } else { strata_apfs::case_fold_key(p.as_str()) };
    let mut first: BTreeMap<String, usize> = BTreeMap::new();
    let mut plan = Vec::new();
    for (index, p) in entries.iter().enumerate() {
        let earlier = first.get(&key(p)).copied();
        first.entry(key(p)).or_insert(index);
        let refuse = |code: Code, msg: String, extra: serde_json::Value| -> StrataError {
            let mut d = json!({ "field": "seed_files", "rule": "seed_files", "index": index, "path": p.as_str() });
            if let (Some(d), Some(x)) = (d.as_object_mut(), extra.as_object()) {
                for (k, v) in x {
                    d.insert(k.clone(), v.clone());
                }
            }
            StrataError::new(code, msg).with_detail(d)
        };
        macro_rules! fail {
            ($code:expr, $msg:expr, $extra:expr) => {{
                if explicit {
                    return Err(refuse($code, $msg, $extra));
                }
                continue;
            }};
        }

        // 1. Inspect the source through pinned parents. A path-based lstat
        // would already have traversed a linked parent before the check.
        if checks && git_metadata(p) {
            fail!(Code::InvalidInput, format!("seed file {p} names git metadata"), json!({ "reason": "git_metadata" }));
        }
        let attrs = match strata_apfs::attrs_of(main, p) {
            Ok(attrs) => attrs,
            Err(e) if e.code == Code::NoSuchPath => continue,
            Err(e) if e.code == Code::NotDirectory => fail!(
                Code::NotDirectory,
                format!("seed file {p} lies under a symlink or non-directory in the main checkout"),
                json!({ "reason": "symlink" })
            ),
            Err(e) => return Err(e),
        };
        let size = attrs.size;
        match &attrs.kind {
            FileKind::File => {}
            FileKind::Symlink { target } if target.to_str().is_some() => {}
            FileKind::Symlink { .. } => fail!(
                Code::InvalidInput,
                format!("seed file {p}: its link target is not UTF-8"),
                json!({ "reason": "link_not_utf8" })
            ),
            FileKind::Dir => fail!(Code::IsDirectory, format!("seed file {p} is a directory"), json!({})),
            kind => {
                let kind = match kind {
                    FileKind::Fifo => "fifo",
                    FileKind::Socket => "socket",
                    FileKind::CharDevice => "char_device",
                    FileKind::BlockDevice => "block_device",
                    _ => unreachable!(),
                };
                fail!(Code::NotFile, format!("seed file {p} is a {kind}"), json!({ "file_type": kind }));
            }
        };

        // 2. tracked
        if git.tree_contains(tree, p)? {
            fail!(Code::InvalidInput, format!("seed file {p} is tracked"), json!({ "reason": "tracked" }));
        }

        // 3. destination
        let mut bad_parent = None;
        for a in ancestors(p) {
            match strata_apfs::attrs_of(base, &a) {
                Ok(at) if matches!(at.kind, FileKind::Dir) => {}
                Ok(_) => {
                    bad_parent = Some(a);
                    break;
                }
                Err(e) if e.code == Code::NoSuchPath => break,
                Err(e) if e.code == Code::NotDirectory => {
                    bad_parent = Some(a);
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(a) = bad_parent {
            fail!(
                Code::InvalidInput,
                format!("seed file {p}: {a} is not a directory in the base"),
                json!({ "reason": "parent_not_directory", "parent": a.as_str() })
            );
        }
        match strata_apfs::attrs_of(base, p) {
            Ok(_) => fail!(
                Code::InvalidInput,
                format!("seed file {p} already exists in the base"),
                json!({ "reason": "exists_in_base" })
            ),
            Err(e) if e.code == Code::NoSuchPath => {}
            Err(e) => return Err(e),
        }
        if let Some(other) = earlier {
            fail!(
                Code::InvalidInput,
                format!("seed file {p} is the same file as entry {other}"),
                json!({ "reason": "duplicate", "other": other })
            );
        }

        // 4. ignored
        // Check directories have a private index. Session bases are
        // clean exports without a gitfile.
        let ignored = if checks {
            git.is_ignored(base, p)?
        } else {
            git.is_ignored_in_export(base, tree, p)?
        };
        if !ignored {
            fail!(Code::InvalidInput, format!("seed file {p} is not ignored"), json!({ "reason": "not_ignored" }));
        }

        if checks && size > CHECK_SEED_LIMIT {
            fail!(Code::TooLarge, format!("seed file {p} exceeds the check limit"),
                json!({ "reason": "seed_too_large", "limit": CHECK_SEED_LIMIT, "size": size }));
        }

        // 5.
        plan.push((p.clone(), attrs));
    }
    if !checks {
        return Ok(plan);
    }
    // A missing target can itself be another seed link. Check the complete
    // set before creating anything, independent of configuration order.
    let links: BTreeSet<_> = plan
        .iter()
        .filter(|(_, a)| matches!(a.kind, FileKind::Symlink { .. }))
        .map(|(p, _)| key(p))
        .collect();
    if links.is_empty() {
        return Ok(plan);
    }
    // A nested seed creates real parent directories before checks start.
    // They can be traversed, but cannot be the file at the end of a link.
    let parents: BTreeSet<_> = plan
        .iter()
        .flat_map(|(p, _)| ancestors(p))
        .map(|p| key(&p))
        .collect();
    let mut safe = Vec::with_capacity(plan.len());
    for (p, attrs) in plan {
        if let FileKind::Symlink { target } = &attrs.kind
            && !check_link(
                base,
                &p,
                target,
                &|q| links.contains(&key(q)),
                &|q| parents.contains(&key(q)),
            )?
        {
            if explicit {
                return Err(StrataError::new(
                    Code::InvalidInput,
                    format!("seed link {p} must stay in the checked tree"),
                )
                .with_detail(
                    json!({"field":"seed_files", "rule":"seed_files", "index":first[&key(&p)],
                        "path":p, "reason":"unsafe_seed_link"}),
                ));
            }
            continue;
        }
        safe.push((p, attrs));
    }
    Ok(safe)
}

// Generated sources and local settings are small. Cap even a source that
// grows after planning and never follow a replacement at either end.
const CHECK_SEED_LIMIT: u64 = 16 * 1024 * 1024;

/// Populate a private check directory from the main checkout. There is no
/// unique source workspace in a multi-session publish. Only the candidate's
/// ignore rules and tracked files decide which local files may be supplied.
pub fn seed_for_checks(cfg: &RepoConfig, git: &Git, dir: &Path, tree: &TreeOid) -> Result<Vec<RepoPath>> {
    let seeds = plan(cfg, git, &cfg.path, dir, tree, true)?;
    for (p, planned) in &seeds {
        let changed = || {
            StrataError::new(
                Code::Drift,
                format!("seed file {p} changed while being copied"),
            )
            .with_detail(json!({ "reason": "seed_changed", "path": p }))
        };
        if let Some(parent) = ancestors(p).last() {
            strata_apfs::mkdir_rooted(dir, parent, 0o755, true)?;
        }
        if let FileKind::Symlink { target } = &planned.kind {
            if strata_apfs::attrs_of(&cfg.path, p)? != *planned {
                return Err(changed());
            }
            strata_apfs::symlink_rooted(dir, p, target.as_os_str())?;
            continue;
        }
        let src = strata_apfs::open_rooted_file(&cfg.path, p)?;
        // An editor can preserve size and mtime across an atomic save.
        // Bind the open descriptor to the original inspection, then check
        // the rooted pathname again in case it moved during the copy.
        let before = src
            .metadata()
            .map_err(|e| classify_io_error(&e, IoSide::Read, &cfg.path.join(p.as_str())))?;
        if before.ino() != planned.inode
            || before.len() != planned.size
            || mtime_of(&before) != planned.mtime
            || crate::activity::ctime_ns(&before) != ns_of(planned.ctime)
        {
            return Err(changed());
        }
        let mut dst = strata_apfs::create_file_rooted(dir, p, before.mode() & 0o700)?;
        let n = std::io::copy(&mut src.take(planned.size), &mut dst)
            .map_err(|e| classify_io_error(&e, IoSide::Write, &dir.join(p.as_str())))?;
        if n != planned.size || strata_apfs::attrs_of(&cfg.path, p)? != *planned {
            return Err(changed());
        }
    }
    Ok(seeds.into_iter().map(|(path, _)| path).collect())
}

fn git_metadata(p: &RepoPath) -> bool {
    p.as_str().split('/').any(|s| s.eq_ignore_ascii_case(".git"))
}

/// A link can go up from its own parent, but never above the repo or
/// through a second link in the candidate. Do not resolve it on the host.
fn check_link(
    dir: &Path,
    path: &RepoPath,
    target: &Path,
    planned_link: &dyn Fn(&RepoPath) -> bool,
    planned_dir: &dyn Fn(&RepoPath) -> bool,
) -> Result<bool> {
    let safe = |at: &Path, directory: bool| {
        let Ok(p) = RepoPath::try_from(at.to_string_lossy().into_owned()) else {
            return Ok(false);
        };
        if git_metadata(&p) || planned_link(&p) || ancestors(&p).iter().any(planned_link) {
            return Ok(false);
        }
        match strata_apfs::attrs_of(dir, &p) {
            Ok(a) => Ok(if directory {
                a.kind == FileKind::Dir
            } else {
                a.kind == FileKind::File
            }),
            Err(e) if e.code == Code::NoSuchPath => Ok(directory == planned_dir(&p)),
            Err(e) if e.code == Code::NotDirectory => Ok(false),
            Err(e) => Err(e),
        }
    };
    let mut at = PathBuf::from(path.as_str());
    at.pop();
    let mut descending = false;
    for component in target.components() {
        match component {
            Component::CurDir => {}
            // Never lexically erase a possible link, including a planned
            // link, from an interior "dir/.." pair.
            Component::ParentDir if (!descending || safe(&at, true)?) && at.pop() => {
                descending = false;
            }
            Component::Normal(name) => {
                descending = true;
                at.push(name);
            }
            _ => return Ok(false),
        }
    }
    safe(&at, false)
}

/// Clone the planned seeds into workspace `to`, under the root, never
/// following symlinks; a symlink seed is recreated from the planned target.
pub fn seed_files(plan: &[SeedSource], to: &Path) -> Result<Vec<SeedRecord>> {
    let mut out = Vec::with_capacity(plan.len());
    for s in plan {
        if let Some(parent) = ancestors(&s.path).last() {
            strata_apfs::mkdir_rooted(to, parent, 0o755, true)?;
        }
        match &s.link {
            Some(target) => strata_apfs::symlink_rooted(to, &s.path, target.as_os_str())?,
            None => strata_apfs::clone_file_rooted(&s.source, to, &s.path, None)?,
        }
        out.push(SeedRecord {
            path: s.path.clone(),
            source: s.source.clone(),
            link: s.link.clone(),
            size: s.size,
            source_mtime: s.source_mtime,
            copied: SystemTime::now(),
        });
    }
    Ok(out)
}

/// Since 0.18, additional instances sharing a target directory write
/// `.connector-<pid>.json`. Match only names the plugin writes.
fn connector_record(name: &str) -> bool {
    name == ".connector.json"
        || name
            .strip_prefix(".connector-")
            .and_then(|s| s.strip_suffix(".json"))
            .is_some_and(|pid| {
                pid.parse::<u32>()
                    .is_ok_and(|n| n != 0 && n.to_string() == pid)
            })
}

/// dev-ports §3.6: a seed cache named `target` was cloned from the main
/// checkout. Drop its discovery records so a fresh workspace never advertises
/// another app's ports. Only the three directories searched by the client count.
pub(crate) fn drop_connector_files(ws: &Path, cache: &RepoPath) -> Result<()> {
    if cache.as_str().rsplit('/').next() != Some("target") {
        return Ok(());
    }
    for dir in [
        cache.clone(),
        rp(format!("{cache}/debug")),
        rp(format!("{cache}/release")),
    ] {
        for entry in strata_apfs::list_dir(ws, Some(&dir)) {
            let (path, _) = match entry {
                Ok(entry) => entry,
                Err(e) if e.code == Code::NoSuchPath => break,
                Err(e) => return Err(e),
            };
            let name = path.as_str().rsplit('/').next();
            if !name.is_some_and(connector_record) {
                continue;
            }
            match strata_apfs::remove_rooted(ws, &path, strata_apfs::RemoveKind::File) {
                Ok(()) => {}
                Err(e) if e.code == Code::NoSuchPath => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// `a`, `a/b`, … for `a/b/c` (proper ancestors, outermost first).
pub(crate) fn ancestors(p: &RepoPath) -> Vec<RepoPath> {
    let s = p.as_str();
    s.match_indices('/').map(|(i, _)| rp(&s[..i])).collect()
}

pub(crate) fn mtime_of(m: &std::fs::Metadata) -> SystemTime {
    m.modified().unwrap_or_else(|_| UNIX_EPOCH + Duration::new(m.mtime().max(0) as u64, m.mtime_nsec().max(0) as u32))
}

/// The xattr a refreshed seed copy carries: `v1 <mtime_ns> <size>` of the
/// copy as strata wrote it. Present only after a refresh; a copy from `new`
/// is described by its store row (size, source mtime: clonefile keeps the
/// source's mtime). Any write to the copy changes its mtime; an editor that
/// replaces the file drops the xattr. Either way the copy no longer matches
/// what strata wrote and is never overwritten.
pub const SEED_MARK: &str = "dev.git-strata.seed";

/// Staging name prefix (layout root) of a seed being refreshed.
pub const SEED_STAGING_PREFIX: &str = ".strata-tmp-seed-";

/// One seed copy `refresh_seeds` replaced with the main checkout's current file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedRefresh {
    pub repo: strata_types::RepoName,
    pub path: RepoPath,
}

/// What strata last wrote at a seed copy: (mtime, size).
pub(crate) type SeedStamp = (SystemTime, u64);

/// What strata last wrote at `copy` (seed row `s`): the refresh mark when
/// the copy carries one, else the row's source mtime and size.
pub(crate) fn written_stamp(copy: &Path, s: &SeedRecord) -> SeedStamp {
    read_mark(copy).unwrap_or((s.source_mtime, s.size))
}

fn ns_of(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

fn time_of(ns: i128) -> Option<SystemTime> {
    let d = Duration::from_nanos(u64::try_from(ns.unsigned_abs()).ok()?);
    if ns >= 0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) }
}

fn cpath(p: &Path) -> Option<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).ok()
}

fn read_mark(p: &Path) -> Option<SeedStamp> {
    let (c, n) = (cpath(p)?, std::ffi::CString::new(SEED_MARK).ok()?);
    let mut buf = [0u8; 96];
    // SAFETY: valid NUL-terminated strings; buf outlives the call and its
    // length is passed.
    let r = unsafe { libc::getxattr(c.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, libc::XATTR_NOFOLLOW) };
    if r < 0 {
        return None;
    }
    let s = std::str::from_utf8(&buf[..r as usize]).ok()?;
    let mut it = s.split(' ');
    if it.next()? != "v1" {
        return None;
    }
    let m = time_of(it.next()?.parse::<i128>().ok()?)?;
    let size = it.next()?.parse::<u64>().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((m, size))
}

fn write_mark(p: &Path, st: SeedStamp) -> std::io::Result<()> {
    let c = cpath(p).ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let n = std::ffi::CString::new(SEED_MARK).expect("no NUL");
    let v = format!("v1 {} {}", ns_of(st.0), st.1);
    // SAFETY: valid NUL-terminated strings; v outlives the call.
    let r = unsafe { libc::setxattr(c.as_ptr(), n.as_ptr(), v.as_ptr().cast(), v.len(), 0, libc::XATTR_NOFOLLOW) };
    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

fn stamp_of(a: &strata_apfs::Attrs) -> SeedStamp {
    (a.mtime, a.size)
}

impl crate::Sessions<'_> {
    /// Keep seed copies current (seed refresh): every regular-file seed of
    /// an active session whose main-checkout source changed since strata
    /// last wrote the copy, and whose copy nobody touched since, is replaced
    /// by a fresh clone of the source (staged at the layout root, then
    /// swapped in with one rename). A copy that was edited, replaced or
    /// removed in the workspace, a seed that is no longer ignored, a symlink
    /// seed and a missing source are left alone (`status` keeps reporting
    /// `SeedStale`). Never reads or logs file contents.
    pub fn refresh_seeds(&self, id: &strata_types::SessionId) -> Result<Vec<SeedRefresh>> {
        self.seeds_pass(id, false)
    }

    /// Read only: the seeds `refresh_seeds` would replace now (before the
    /// ignore check). Lets a caller take the session's queue only when
    /// there is something to do.
    pub fn seeds_due(&self, id: &strata_types::SessionId) -> Result<Vec<SeedRefresh>> {
        self.seeds_pass(id, true)
    }

    fn seeds_pass(&self, id: &strata_types::SessionId, dry: bool) -> Result<Vec<SeedRefresh>> {
        let rec = self.live_session(id)?;
        if rec.lifecycle != strata_store::Lifecycle::Active {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for (repo, row) in &rec.workspaces {
            if row.health != strata_store::Health::Ok || row.seeds.is_empty() {
                continue;
            }
            let Some(ws) = rec.manifest.repos.get(repo) else { continue };
            let git = self.git(repo)?;
            for s in row.seeds.iter().map(SeedRecord::from) {
                if s.link.is_none() && refresh_one(git, &ws.path, repo, &s, dry)? {
                    out.push(SeedRefresh { repo: repo.clone(), path: s.path.clone() });
                }
            }
        }
        Ok(out)
    }
}

fn refresh_one(git: &Git, ws: &Path, repo: &strata_types::RepoName, s: &SeedRecord, dry: bool) -> Result<bool> {
    // The source: a regular file whose stamp differs from what was written.
    let src = match lstat(&s.source).map_err(|e| classify_io_error(&e, IoSide::Read, &s.source))? {
        Some(m) if m.file_type().is_file() => m,
        _ => return Ok(false),
    };
    let src_stamp = (mtime_of(&src), src.len());
    // The copy: a regular file, reached without following symlinks.
    let copy = match strata_apfs::attrs_of(ws, &s.path) {
        Ok(a) if matches!(a.kind, FileKind::File) => a,
        Ok(_) => return Ok(false),
        Err(e) if matches!(e.code, Code::NoSuchPath | Code::NotDirectory) => return Ok(false),
        Err(e) => return Err(e),
    };
    let copy_path = ws.join(s.path.as_str());
    let written = written_stamp(&copy_path, s);
    if stamp_of(&copy) != written || src_stamp == written {
        return Ok(false);
    }
    if dry {
        return Ok(true);
    }
    if !git.is_ignored(ws, &s.path)? {
        return Ok(false);
    }
    let Some(layout) = ws.parent() else { return Ok(false) };
    let tmp = rp(format!("{SEED_STAGING_PREFIX}{}", crate::sys::random_hex(8)));
    let dst = rp(format!("{repo}/{}", s.path));
    strata_apfs::clone_file_rooted(&s.source, layout, &tmp, None)?;
    let tmp_path = layout.join(tmp.as_str());
    let undo = |e: StrataError| -> StrataError {
        let _ = strata_apfs::remove_rooted(layout, &tmp, strata_apfs::RemoveKind::File);
        e
    };
    let fresh = strata_apfs::attrs_of(layout, &tmp).map_err(undo)?;
    write_mark(&tmp_path, stamp_of(&fresh)).map_err(|e| undo(classify_io_error(&e, IoSide::Write, &tmp_path)))?;
    strata_apfs::rename_rooted(layout, &tmp, &dst, strata_apfs::RenameMode::Swap).map_err(undo)?;
    // `tmp` now holds the old copy. Written to between the check and the
    // swap: put it back and keep the edit.
    let old = strata_apfs::attrs_of(layout, &tmp)?;
    if stamp_of(&old) != written || old.inode != copy.inode {
        strata_apfs::rename_rooted(layout, &tmp, &dst, strata_apfs::RenameMode::Swap)?;
        strata_apfs::remove_rooted(layout, &tmp, strata_apfs::RemoveKind::File)?;
        return Ok(false);
    }
    strata_apfs::remove_rooted(layout, &tmp, strata_apfs::RemoveKind::File)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_instance_records_are_removed_only_in_discovery_directories() {
        let d = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(d.path()).unwrap();
        let records = [
            "target/.connector-123.json",
            "target/.connector-456.json",
            "target/debug/.connector-789.json",
            "target/release/.connector-101.json",
        ];
        let keep = [
            "target/.connector-settings.json",
            "target/.connector-.json",
            "target/.connector-0.json",
            "target/.connector-001.json",
            "target/.connector-4294967296.json",
            "target/.connector-123.json.tmp",
            "target/debug/deps/.connector-123.json",
            "node_modules/.connector-123.json",
        ];
        for file in records.into_iter().chain(keep) {
            let path = ws.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"{}").unwrap();
        }
        let link = ws.join("target/.connector-222.json");
        std::os::unix::fs::symlink(ws.join(keep[0]), &link).unwrap();

        drop_connector_files(&ws, &rp("target")).unwrap();
        drop_connector_files(&ws, &rp("node_modules")).unwrap();
        for file in records {
            assert!(!ws.join(file).exists(), "{file}");
        }
        assert!(!link.is_symlink());
        for file in keep {
            assert!(ws.join(file).is_file(), "{file}");
        }
    }

    #[test]
    fn connector_cleanup_never_follows_a_linked_profile_directory() {
        let d = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(d.path()).unwrap();
        std::fs::create_dir(ws.join("target")).unwrap();
        std::os::unix::fs::symlink(&ws, ws.join("target/debug")).unwrap();
        let outside = ws.join(".connector-42.json");
        std::fs::write(&outside, b"{}").unwrap();

        let err = drop_connector_files(&ws, &rp("target")).unwrap_err();
        assert_eq!(err.code, Code::NotDirectory);
        assert!(outside.is_file());
    }

    #[test]
    fn connector_files_are_dropped_only_from_target_caches() {
        let d = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(d.path()).unwrap();
        for dir in ["src-tauri/target/debug", "node_modules"] {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
        for f in ["src-tauri/target/.connector.json", "src-tauri/target/debug/.connector.json", "node_modules/.connector.json"] {
            std::fs::write(ws.join(f), b"{}").unwrap();
        }
        // release/ is absent: fine.
        drop_connector_files(&ws, &crate::sys::rp("src-tauri/target")).unwrap();
        drop_connector_files(&ws, &crate::sys::rp("node_modules")).unwrap();
        assert!(!ws.join("src-tauri/target/.connector.json").exists());
        assert!(!ws.join("src-tauri/target/debug/.connector.json").exists());
        assert!(ws.join("src-tauri/target/debug").is_dir());
        assert!(ws.join("node_modules/.connector.json").exists(), "not a target cache");
        // a missing cache dir is fine too
        drop_connector_files(&ws, &crate::sys::rp("target")).unwrap();
    }
}
