//! Refs under `refs/strata/` and ancestry (§5.10).

use serde_json::json;
use strata_types::{Code, CommitOid, StrataError};

use crate::command::{Opts, Out, failed};
use crate::err::errd;
use crate::{Git, Result};

pub(crate) const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// A local approximation of `git check-ref-format` for names gitio reads
/// or writes, restricted to `refs/strata/`.
pub(crate) fn check_strata_ref(name: &str) -> Result<()> {
    let bad = |why: &str| -> StrataError {
        errd(
            Code::InvalidInput,
            format!("ref {name:?} refused: {why}"),
            json!({ "ref": name }),
        )
    };
    let Some(rest) = name.strip_prefix("refs/strata/") else {
        return Err(bad("not under refs/strata/"));
    };
    if rest.is_empty() {
        return Err(bad("empty name"));
    }
    if !ref_format_ok(name) {
        return Err(bad("not a valid ref name"));
    }
    Ok(())
}

/// git's ref-name rules (check-ref-format without options).
pub(crate) fn ref_format_ok(name: &str) -> bool {
    if name.is_empty() || name.ends_with('/') || name.ends_with('.') || name == "@" {
        return false;
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return false;
    }
    for c in name.bytes() {
        if c < 0x20
            || c == 0x7f
            || matches!(c, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        {
            return false;
        }
    }
    for comp in name.split('/') {
        if comp.is_empty() || comp.starts_with('.') || comp.ends_with(".lock") {
            return false;
        }
    }
    true
}

/// [`Git::strata_refs_stamp`]: one entry per file, `None` for an absent one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefsStamp(Vec<Option<[i64; 7]>>);

/// `Some(None)`: absent; `None`: the stat failed otherwise.
fn file_stamp(path: &std::path::Path) -> Option<Option<[i64; 7]>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) => Some(Some([
            m.dev() as i64,
            m.ino() as i64,
            m.size() as i64,
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ])),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

pub(crate) fn parse_oid(out: &[u8], what: &str) -> Result<CommitOid> {
    let s = String::from_utf8_lossy(out);
    let line = s.lines().next().unwrap_or("").trim();
    CommitOid::try_from(line.to_string()).map_err(|_| {
        errd(
            Code::Unknown,
            format!("git {what} printed no commit id"),
            json!({ "stdout": s.to_string() }),
        )
    })
}

impl Git {
    /// The configured checkout's local branch and its commit. A detached or
    /// unborn HEAD has no local branch tip to compare with a publish chain.
    pub fn checkout_branch(&self) -> Result<Option<(String, CommitOid)>> {
        let mut c = self.command();
        c.current_dir(&self.inner.root_real)
            .args(["symbolic-ref", "--quiet", "HEAD"]);
        let out = self.run(c, Opts::c().timeout(crate::command::QUERY_TIMEOUT))?;
        if out.status == Some(1) {
            return Ok(None);
        }
        if !out.ok() {
            return Err(failed("symbolic-ref", &out));
        }
        let Some(name) = std::str::from_utf8(&out.stdout)
            .ok()
            .map(|s| s.trim_end_matches('\n'))
            .filter(|s| s.starts_with("refs/heads/") && ref_format_ok(s))
        else {
            return Ok(None);
        };
        Ok(self
            .resolve_commit_with(name, Opts::c().timeout(crate::command::QUERY_TIMEOUT))?
            .map(|tip| (name["refs/heads/".len()..].to_owned(), tip)))
    }

    /// The commit `name` (under `refs/strata/`) points at, or `None`.
    pub fn read_ref(&self, name: &str) -> Result<Option<CommitOid>> {
        check_strata_ref(name)?;
        self.resolve_commit(name)
    }

    /// [`Git::read_ref`] of several refs under `refs/strata/` in one
    /// `for-each-ref`, in the order given (`None` for an absent ref), bounded
    /// by `timeout`. A ref that is not a commit is read again with
    /// `read_ref`, so the result is always what `read_ref` would return.
    pub fn read_strata_refs(
        &self,
        names: &[&str],
        timeout: std::time::Duration,
    ) -> Result<Vec<Option<CommitOid>>> {
        for n in names {
            check_strata_ref(n)?;
        }
        let mut c = self.repo_command();
        c.args([
            "for-each-ref",
            "--format=%(refname)%00%(objecttype)%00%(objectname)",
        ])
        .args(names);
        let out = self.run(c, Opts::c().timeout(timeout))?;
        if !out.ok() {
            return Err(failed("for-each-ref", &out));
        }
        let listed = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut found: std::collections::BTreeMap<&str, (&str, &str)> =
            std::collections::BTreeMap::new();
        for line in listed.lines() {
            let mut f = line.split('\0');
            if let (Some(name), Some(kind), Some(oid)) = (f.next(), f.next(), f.next()) {
                found.insert(name, (kind, oid));
            }
        }
        names
            .iter()
            .map(|n| match found.get(n) {
                None => Ok(None),
                Some(("commit", oid)) => parse_oid(oid.as_bytes(), "for-each-ref").map(Some),
                Some(_) => self.resolve_commit(n),
            })
            .collect()
    }

    /// The commit refs under `prefix` (inside `refs/strata/`, ending in `/`),
    /// each by the rest of its name.
    pub fn strata_refs_under(&self, prefix: &str) -> Result<Vec<(String, CommitOid)>> {
        check_strata_ref(&format!("{prefix}x"))?;
        let mut c = self.repo_command();
        c.args(["for-each-ref", "--format=%(objectname) %(refname)", prefix]);
        let out = self.run(c, Opts::c())?;
        if !out.ok() {
            return Err(failed("for-each-ref", &out));
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| {
                let (oid, name) = line
                    .split_once(' ')
                    .and_then(|(o, n)| Some((o, n.strip_prefix(prefix)?)))
                    .ok_or_else(|| failed("for-each-ref line", &out))?;
                Ok((name.to_owned(), parse_oid(oid.as_bytes(), "for-each-ref")?))
            })
            .collect()
    }

    /// How the storage of `names` (under `refs/strata/`) looks on disk: each
    /// loose ref file, `packed-refs` and the reftable list, by device,
    /// inode, size and times. Git replaces these files (a lock file renamed
    /// into place) on every change, so an equal stamp means the refs read as
    /// they did when it was taken. `None` when a name is refused or a stat
    /// fails for another reason than absence. Opens no descriptor.
    pub fn strata_refs_stamp(&self, names: &[&str]) -> Option<RefsStamp> {
        let dir = self.common_dir();
        let mut files = Vec::with_capacity(names.len() + 2);
        for n in names {
            check_strata_ref(n).ok()?;
            files.push(file_stamp(&dir.join(n))?);
        }
        files.push(file_stamp(&dir.join("packed-refs"))?);
        files.push(file_stamp(&dir.join("reftable/tables.list"))?);
        Some(RefsStamp(files))
    }

    /// `rev-parse --verify --quiet <rev>^{commit}`: exit 1 → None.
    pub(crate) fn resolve_commit(&self, rev: &str) -> Result<Option<CommitOid>> {
        self.resolve_commit_with(rev, Opts::c())
    }

    fn resolve_commit_with(&self, rev: &str, opts: Opts) -> Result<Option<CommitOid>> {
        let mut c = self.repo_command();
        c.args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
            .arg(format!("{rev}^{{commit}}"));
        let out = self.run(c, opts)?;
        match out.status {
            Some(0) => Ok(Some(parse_oid(&out.stdout, "rev-parse")?)),
            Some(1) => Ok(None),
            _ => Err(failed("rev-parse", &out)),
        }
    }

    /// Resolve a caller-supplied local revision without interpreting options.
    pub fn resolve_rev(&self, rev: &str) -> Result<Option<CommitOid>> {
        if rev.is_empty()
            || rev.len() > 256
            || rev.starts_with('-')
            || rev.contains(['\0', '\n', '\r'])
        {
            return Err(errd(
                Code::InvalidInput,
                "invalid base revision",
                json!({"reason":"base_rev"}),
            ));
        }
        self.resolve_commit(rev)
    }

    /// Refs of every namespace containing a commit (including other pins).
    pub fn refs_containing(&self, oid: &CommitOid) -> Result<Vec<String>> {
        let mut c = self.repo_command();
        c.args([
            "for-each-ref",
            "--format=%(refname)",
            "--contains",
            oid.as_str(),
        ]);
        let out = self.run(c, Opts::c())?;
        if !out.ok() {
            return Err(failed("for-each-ref", &out));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// Whether `ancestor` is an ancestor of (or equal to) `descendant`.
    pub fn is_ancestor(&self, ancestor: &CommitOid, descendant: &CommitOid) -> Result<bool> {
        let mut c = self.repo_command();
        c.args([
            "merge-base",
            "--is-ancestor",
            ancestor.as_str(),
            descendant.as_str(),
        ]);
        let out = self.run(c, Opts::default())?;
        match out.status {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(self.missing_commit_or(
                &[ancestor, descendant],
                "merge-base --is-ancestor",
                &out,
            )),
        }
    }

    /// A best common ancestor (the one git prints), or `None`.
    pub fn merge_base(&self, a: &CommitOid, b: &CommitOid) -> Result<Option<CommitOid>> {
        let mut c = self.repo_command();
        c.args(["merge-base", a.as_str(), b.as_str()]);
        let out = self.run(c, Opts::default())?;
        match out.status {
            Some(0) => Ok(Some(parse_oid(&out.stdout, "merge-base")?)),
            Some(1) if out.stdout.iter().all(|b| b.is_ascii_whitespace()) => Ok(None),
            _ => Err(self.missing_commit_or(&[a, b], "merge-base", &out)),
        }
    }

    /// `NoSuchCommit` for the first of `oids` that is not a commit here,
    /// else `Unknown` for the failed command.
    pub(crate) fn missing_commit_or(
        &self,
        oids: &[&CommitOid],
        what: &str,
        out: &Out,
    ) -> StrataError {
        for o in oids {
            match self.resolve_commit(o.as_str()) {
                Ok(None) => {
                    return errd(
                        Code::NoSuchCommit,
                        format!("commit {} is not in the repository", o.as_str()),
                        json!({ "commit": o.as_str() }),
                    );
                }
                Ok(Some(_)) => {}
                Err(e) => return e,
            }
        }
        failed(what, out)
    }

    /// Compare-and-swap `name` from `old` (None = absent) to `new`.
    pub fn update_ref(&self, name: &str, new: &CommitOid, old: Option<&CommitOid>) -> Result<()> {
        check_strata_ref(name)?;
        let mut c = self.repo_command();
        c.args([
            "update-ref",
            "-m",
            "strata",
            "--end-of-options",
            name,
            new.as_str(),
        ])
        .arg(old.map(|o| o.as_str()).unwrap_or(ZERO_OID));
        let out = self.run(c, Opts::c())?;
        if out.ok() {
            return Ok(());
        }
        Err(self.cas_failure(name, old, "update-ref", &out))
    }

    /// Compare-and-swap delete of `name` (must currently be `old`).
    pub fn delete_ref(&self, name: &str, old: &CommitOid) -> Result<()> {
        check_strata_ref(name)?;
        let mut c = self.repo_command();
        c.args([
            "update-ref",
            "-m",
            "strata",
            "-d",
            "--end-of-options",
            name,
            old.as_str(),
        ]);
        let out = self.run(c, Opts::c())?;
        if out.ok() {
            return Ok(());
        }
        Err(self.cas_failure(name, Some(old), "update-ref -d", &out))
    }

    fn cas_failure(
        &self,
        name: &str,
        expected: Option<&CommitOid>,
        what: &str,
        out: &Out,
    ) -> StrataError {
        let stderr = out.stderr_str();
        let actual = match self.read_ref(name) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let moved = stderr.contains("but expected")
            || stderr.contains("reference already exists")
            || actual.as_ref() != expected;
        if !moved {
            return failed(what, out);
        }
        errd(
            Code::HeadMoved,
            format!("{name} moved"),
            json!({
                "ref": name,
                "expected": expected.map(|o| o.as_str()),
                "actual": actual.as_ref().map(|o| o.as_str()),
            }),
        )
    }
}
