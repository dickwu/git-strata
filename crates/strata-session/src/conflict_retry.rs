//! Private retry inputs in rebase_pending.detail_json. The display list
//! is capped, so it cannot serve as the list of paths to watch.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_gitio::Git;
use strata_overlay::{Base, Overlay, overlay_side, workspace_side};
use strata_store::RebasePending;
use strata_types::{BlobId, RepoPath, TreeOid};

use crate::Result;

const KEY: &str = "conflict_retry";

#[derive(Serialize, Deserialize)]
pub struct Inputs {
    tree: TreeOid,
    ours: BTreeMap<RepoPath, Option<(BlobId, u32)>>,
}

/// Capture the exact overlay used by G3 or G4. Re-reading the workspace
/// after a conflict could swallow an edit that raced the preview.
pub fn detail<'a>(
    paths: impl IntoIterator<Item = &'a RepoPath>,
    overlay: &Overlay,
    old: &Base,
    new: &Base,
) -> Value {
    let inputs = Inputs {
        tree: new.r#gen.tree.clone(),
        ours: paths
            .into_iter()
            .map(|p| (p.clone(), overlay_side(overlay, old, p)))
            .collect(),
    };
    let mut detail = crate::conflict_detail(inputs.ours.keys());
    detail[KEY] = json!(inputs);
    detail
}

fn saved(row: &RebasePending) -> Option<&Value> {
    if row.attempts == 0
        || !matches!(
            row.reason.as_str(),
            "conflicts" | "open_files" | "recent_writes"
        )
    {
        return None;
    }
    row.detail.as_ref()?.get(KEY)
}

/// A quiet-window or open-file deferral has no new projection of its own.
pub fn carry(row: &RebasePending, detail: &mut Value) {
    if let Some(inputs) = saved(row) {
        detail[KEY] = inputs.clone();
    }
}

/// Keep the uncapped path set and blob identities off the wire.
pub fn public_detail(detail: &Value) -> Value {
    let Some(fields) = detail.as_object().filter(|m| m.contains_key(KEY)) else {
        return detail.clone();
    };
    Value::Object(
        fields
            .iter()
            .filter(|(k, _)| *k != KEY)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}

impl Inputs {
    /// Old rows without a snapshot keep the ordinary timer.
    pub fn for_pending(row: &RebasePending) -> Option<Self> {
        Self::deserialize(saved(row)?).ok()
    }

    /// Compare literal entries in the two immutable trees, including
    /// deletions and mode changes. No merge or full workspace scan is needed.
    pub fn changed(&self, git: &Git, root: &Path, tree: &TreeOid) -> Result<bool> {
        if self.tree != *tree {
            let paths: Vec<_> = self.ours.keys().cloned().collect();
            for chunk in paths.chunks(64) {
                let before = git.tree_items(&self.tree, chunk)?;
                let after = git.tree_items(tree, chunk)?;
                if chunk
                    .iter()
                    .any(|p| before.get(p.as_str()) != after.get(p.as_str()))
                {
                    return Ok(true);
                }
            }
        }
        for (path, side) in &self.ours {
            if workspace_side(root, path)? != *side {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
