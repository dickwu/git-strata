//! What two trees hold differently, path by path. Tree objects only: no
//! attributes, no filters and no rename detection take part.

use strata_types::TreeOid;

use crate::command::{Opts, failed};
use crate::err::lossy;
use crate::{Git, Result};

/// What a tree names at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeSide {
    /// git mode (`0o100644`, `0o100755`, `0o120000`, `0o160000`).
    pub mode: u32,
    /// The object id (40 hex).
    pub oid: String,
}

/// One path that differs. `None`: that tree has no file there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeChange {
    pub path: String,
    pub old: Option<TreeSide>,
    pub new: Option<TreeSide>,
}

/// `000000` is how git writes "not there".
fn side(mode: &str, oid: &str) -> Option<Option<TreeSide>> {
    let mode = u32::from_str_radix(mode, 8).ok()?;
    let oid = oid.to_owned();
    Some((mode != 0).then_some(TreeSide { mode, oid }))
}

/// `:<old mode> <new mode> <old oid> <new oid> <status>`.
fn change(head: &[u8], path: &[u8]) -> Option<TreeChange> {
    let head = std::str::from_utf8(head).ok()?.strip_prefix(':')?;
    let mut fields = head.split(' ');
    let (old_mode, new_mode) = (fields.next()?, fields.next()?);
    let (old_oid, new_oid) = (fields.next()?, fields.next()?);
    Some(TreeChange {
        path: lossy(path),
        old: side(old_mode, old_oid)?,
        new: side(new_mode, new_oid)?,
    })
}

impl Git {
    /// Every path that differs between two trees, in git's path order. A
    /// rename is a deletion and an addition; a file that became a directory
    /// is a deletion and an addition of each file below it.
    pub fn tree_changes(&self, old: &TreeOid, new: &TreeOid) -> Result<Vec<TreeChange>> {
        let mut c = self.repo_command();
        c.args(["diff-tree", "-r", "-z", "--raw", "--no-renames"]);
        c.args(["--no-abbrev", old.as_str(), new.as_str(), "--"]);
        let out = self.run(c, Opts::c())?;
        if !out.ok() {
            return Err(failed("diff-tree", &out));
        }
        let mut fields = out.stdout.split(|b| *b == 0);
        let mut changes = Vec::new();
        while let Some(head) = fields.next().filter(|head| !head.is_empty()) {
            let path = fields.next().unwrap_or_default();
            changes.push(change(head, path).ok_or_else(|| failed("diff-tree records", &out))?);
        }
        Ok(changes)
    }
}
