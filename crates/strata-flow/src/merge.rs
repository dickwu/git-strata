use std::collections::{BTreeMap, BTreeSet};

use globset::GlobBuilder;
use serde_json::{Value, json};
use strata_types::{Code, RepoName, StrataError};

use crate::{Flow, Result, SCHEMA_VERSION, StepDefaults};

/// Layer 0 supplies policy, not a named flow.
pub fn builtin_defaults() -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "vars": {}, "env": {},
        "defaults": StepDefaults::default(),
        "steps": []
    })
}

/// Merge objects recursively, deleting null-valued keys. Everything else
/// (including an entire steps array) replaces the previous value as a unit.
pub fn deep_merge(base: &mut Value, overlay: Value) {
    merge(base, overlay, true);
}

fn merge(base: &mut Value, overlay: Value, delete_nulls: bool) {
    let Value::Object(fields) = overlay else {
        *base = overlay;
        return;
    };
    if !base.is_object() {
        *base = Value::Object(Default::default());
    }
    let object = base.as_object_mut().unwrap();
    for (key, value) in fields {
        if delete_nulls && value.is_null() {
            object.remove(&key);
        } else {
            merge(
                object.entry(key).or_insert(Value::Null),
                value,
                delete_nulls,
            );
        }
    }
}

/// The caller can use [`Layers::checkout_repo`] after supplying `global` and
/// `repo` to locate the main-checkout document and resolve the publish branch.
#[derive(Default)]
pub struct Layers {
    /// Layer 1, if present.
    pub global: Option<Value>,
    /// Layer 2, from the selected repo's main checkout, not a session.
    pub checkout: Option<Value>,
    /// The selected repo's publish branch, with Config defaults applied.
    pub publish_branch: Option<String>,
    /// `--repo`, also used to select the main checkout.
    pub repo: Option<RepoName>,
    /// `--branch`, taking precedence over `publish_branch`.
    pub branch: Option<String>,
    /// Already split `--var` assignments, last value per key.
    pub vars: BTreeMap<String, String>,
    /// Explicit `--skip` step names.
    pub skip: BTreeSet<String>,
}

impl Layers {
    pub fn checkout_repo(&self) -> Result<Option<RepoName>> {
        if let Some(repo) = &self.repo {
            return Ok(Some(repo.clone()));
        }
        // Layer 0 has no repo, so only the global document can supply it.
        match self.global.as_ref().and_then(|doc| doc.get("repo")) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|_| invalid("F1", "repo", "invalid flow repo")),
        }
    }
}

/// CLI metadata stays outside the document. Preserve even unknown skip names
/// and the origin of presets for the later skipped-capture checks.
#[derive(Debug)]
pub struct AssembledFlow {
    pub flow: Flow,
    pub branch: Option<String>,
    pub skip: BTreeSet<String>,
    pub preset_vars: BTreeSet<String>,
}

/// Apply the five layers, then decode the merged schema. This is not static
/// validation: e.g. step count, command combinations and references are unchecked.
pub fn assemble(name: &str, layers: Layers) -> Result<AssembledFlow> {
    let repo = layers.checkout_repo()?;
    let branch = layers.branch.or(layers.publish_branch);
    let mut document = builtin_defaults();
    let mut overrides = Overrides::default();
    if let Some(global) = layers.global {
        overrides.merge_layer(&mut document, global, "global")?;
    }
    if repo.is_some()
        && let Some(checkout) = layers.checkout
    {
        overrides.merge_layer(&mut document, checkout, "checkout")?;
    }
    overrides.apply(&mut document, repo.as_ref(), branch.as_deref())?;

    if let Some(repo) = layers.repo {
        document["repo"] = json!(repo);
    }
    if layers.vars.keys().any(|key| is_builtin(key)) {
        return Err(invalid(
            "F2",
            "vars",
            "--var cannot override a built-in variable",
        ));
    }
    if !layers.vars.is_empty() {
        deep_merge(&mut document, json!({"vars": layers.vars}));
    }
    if document["name"] != name {
        return Err(invalid(
            "F1",
            "name",
            "flow name must match the requested name",
        ));
    }
    if document["schema_version"] != SCHEMA_VERSION {
        return Err(invalid(
            "F1",
            "schema_version",
            "expected flow schema version 1",
        ));
    }
    // A serde error can quote user-provided values, including vars and env.
    let flow = serde_json::from_value(document)
        .map_err(|_| invalid("F1", "flow", "invalid flow field or type"))?;
    Ok(AssembledFlow {
        flow,
        branch,
        skip: layers.skip,
        preset_vars: layers.vars.into_keys().collect(),
    })
}

#[derive(Default)]
struct Overrides {
    repos: BTreeMap<String, Value>,
    branches: BTreeMap<String, Value>,
}

impl Overrides {
    fn merge_layer(&mut self, document: &mut Value, mut layer: Value, source: &str) -> Result<()> {
        let fields = layer
            .as_object_mut()
            .ok_or_else(|| invalid("F1", source, "expected a flow object"))?;
        for (key, table) in [("repos", &mut self.repos), ("branches", &mut self.branches)] {
            let Some(entries) = fields.remove(key) else {
                continue;
            };
            merge_table(table, key, entries)?;
        }
        deep_merge(document, layer);
        Ok(())
    }

    fn apply(
        mut self,
        document: &mut Value,
        repo: Option<&RepoName>,
        branch: Option<&str>,
    ) -> Result<()> {
        if let Some(repo) = repo
            && let Some(patch) = self.repos.remove(repo.as_str())
        {
            deep_merge(document, patch);
        }
        // BTreeMap orders by pattern text, regardless of serde_json map order.
        for (pattern, patch) in self.branches {
            let glob = GlobBuilder::new(&pattern)
                .literal_separator(false)
                .build()
                .map_err(|_| invalid("F1", "branches", "invalid branch glob"))?;
            if branch.is_some_and(|name| glob.compile_matcher().is_match(name)) {
                deep_merge(document, patch);
            }
        }
        Ok(())
    }
}

// Tables and selectors can be deleted by a higher layer. A null *inside*
// a patch, however, must survive until the patch is applied at layer 3.
fn merge_table(table: &mut BTreeMap<String, Value>, key: &str, entries: Value) -> Result<()> {
    let entries = match entries {
        Value::Null => {
            table.clear();
            return Ok(());
        }
        Value::Object(entries) => entries,
        _ => return Err(invalid("F1", key, "expected an override map")),
    };
    for (selector, patch) in entries {
        if patch.is_null() {
            table.remove(&selector);
            continue;
        }
        if !patch.is_object() || patch.get("repos").is_some() || patch.get("branches").is_some() {
            return Err(invalid(
                "F1",
                key,
                "expected an object without nested overrides",
            ));
        }
        merge(table.entry(selector).or_default(), patch, false);
    }
    Ok(())
}

/// The reserved root names from the flow variable registry, including the
/// context-dependent names even when the corresponding context is absent.
pub fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "run_id"
            | "flow"
            | "handoff_dir"
            | "handoff_manifest"
            | "step_name"
            | "step_index"
            | "step_dir"
            | "session_id"
            | "session_dir"
            | "ticket"
            | "repo"
            | "repo_dir"
            | "repo_main"
            | "branch"
            | "origin_head"
            | "strata_bin"
            | "date"
            | "now"
            | "home"
            | "verdict"
            | "review"
    )
}

fn invalid(rule: &str, field: &str, message: &str) -> StrataError {
    StrataError::new(Code::InvalidInput, message).with_detail(json!({
        "reason": "flow_invalid", "rule": rule, "step": null,
        "field": field, "message": message
    }))
}
