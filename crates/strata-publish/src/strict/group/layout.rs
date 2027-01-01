//! Populate a private sibling layout from the immutable plan, never a
//! workspace. The ordinary publish layout also uses this path for a group.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;
use strata_apfs::{Attrs, FileKind};
use strata_deps::ProposalState;
use strata_types::{
    Code, DepsFacts, DepsSetId, PlanRepo, PlanValidation, PublishPlan, RepoName, RepoPath,
    StrataError, SyncDeps,
};

use super::{at_repo, pins};
use crate::{Ctx, Result};

pub(super) type Evidence = BTreeMap<RepoName, PlanValidation>;

/// Files in the clean exports, before attaching private indexes or cloning
/// dependencies. Ignored build output and private tool caches can still be
/// created. A change to an input invalidates the checks, even if restored.
pub(super) struct Inputs {
    files: Vec<(RepoPath, Attrs)>,
    installs: BTreeMap<RepoName, String>,
}

impl Inputs {
    fn capture(root: &Path, own: Option<&RepoName>) -> Result<Self> {
        let mut files = Vec::new();
        // A read-only git command can refresh the private staging index.
        let private = own.map(|name| format!(".git-{name}"));
        let source = |p: &Path| p.to_str() != private.as_deref();
        for entry in strata_apfs::walk(root, &source) {
            let (path, attrs) = entry?;
            if attrs.kind != FileKind::Dir {
                files.push((path, attrs));
            }
        }
        Ok(Self {
            files,
            installs: BTreeMap::new(),
        })
    }

    pub(super) fn verify(&self, ctx: &Ctx, root: &Path) -> Result<()> {
        for (path, before) in &self.files {
            if strata_apfs::attrs_of(root, path).as_ref() != Ok(before) {
                let message = format!("a group check changed the exported input {}", path.as_str());
                return Err(StrataError::new(Code::CheckMutates, message)
                    .with_detail(json!({"reason":"group_input_changed", "path":path})));
            }
        }
        // The initial file list cannot see a new member of an install-input
        // directory. Recompute the canonical hash before any further command.
        for (name, expected) in &self.installs {
            let (cfg, git) = ctx.sessions.repo_handles(name)?;
            if !cfg.install_inputs.is_empty() {
                let now = strata_deps::inputs_hash(cfg, git, &root.join(name.as_str()))?;
                if &now != expected {
                    let message = format!("a group check changed the install inputs of {name}");
                    return Err(
                        StrataError::new(Code::CheckMutates, message).with_detail(json!({
                            "reason":"group_input_changed", "input_repo":name,
                            "inputs_hash":expected, "now":now,
                        })),
                    );
                }
            }
        }
        Ok(())
    }
}

/// `own` is already staged during a real publish. A preflight exports every
/// participant, including any that a previous run already delivered.
pub(super) fn place(
    ctx: &Ctx,
    plan: &PublishPlan,
    root: &Path,
    own: Option<&RepoName>,
) -> Result<(Evidence, Inputs)> {
    let siblings = pins::read_only(plan);
    for part in &plan.repos {
        if own != Some(&part.repo) {
            let (_, git) = ctx.sessions.repo_handles(&part.repo)?;
            git.export_tree(&part.tree, &root.join(part.repo.as_str()))
                .map_err(|e| at_repo(e, &part.repo))?;
        }
    }
    for (name, pin) in &siblings {
        let (_, git) = ctx.sessions.repo_handles(name)?;
        // Re-export just the pinned tree. A base may contain dependencies
        // from before a source-only move. Never copy those into a check.
        git.export_tree(&pin.base.tree, &root.join(name.as_str()))
            .map_err(|e| at_repo(e, name))?;
    }
    // The same rooted link policy as a strict flow, before any command.
    strata_overlay::input_fingerprint(root)?;
    let mut inputs = Inputs::capture(root, own)?;
    let mut observed = BTreeMap::new();
    for part in &plan.repos {
        let name = &part.repo;
        let dir = root.join(name.as_str());
        if own != Some(name) {
            attach(ctx, part, root, &dir).map_err(|e| at_repo(e, name))?;
        }
        let expected = part.validation.as_ref().map(|v| &v.deps);
        let sealed = dependencies(ctx, name, &dir, expected).map_err(|e| at_repo(e, name))?;
        // Seeds never reach git.stage, including on deletion paths. Protect
        // the copies just like the exported inputs until checks finish.
        if part.rules.contains_key("seed_files") {
            let (cfg, git) = ctx.sessions.repo_handles(name)?;
            let seeds = strata_session::seed_for_checks(cfg, git, &dir, &part.tree)
                .map_err(|e| at_repo(e, name))?;
            for seed in seeds {
                let path = RepoPath::try_from(format!("{name}/{seed}"))?;
                let attrs = strata_apfs::attrs_of(root, &path)?;
                inputs.files.push((path, attrs));
            }
        }
        inputs
            .installs
            .insert(name.clone(), sealed.inputs_hash.clone());
        observed.insert(name.clone(), sealed);
    }
    for (name, pin) in siblings {
        let sealed = dependencies(ctx, name, &root.join(name.as_str()), Some(&pin.base.deps))
            .map_err(|e| at_repo(e, name))?;
        inputs.installs.insert(name.clone(), sealed.inputs_hash);
    }
    Ok((observed, inputs))
}

/// Checks such as dev-link need a private index with the candidate tracked.
fn attach(ctx: &Ctx, part: &PlanRepo, root: &Path, dir: &Path) -> Result<()> {
    let (_, git) = ctx.sessions.repo_handles(&part.repo)?;
    let gitdir = root.join(format!("+git-{}", part.repo));
    git.attach_staging(dir, &gitdir, &part.target.base)?;
    let paths = part
        .diff
        .iter()
        .map(|d| RepoPath::try_from(d.path.clone()))
        .collect::<Result<Vec<_>>>()?;
    let staged = git.stage(dir, &paths)?;
    if staged != part.tree {
        return Err(
            StrataError::new(Code::Drift, "the exported group candidate changed").with_detail(
                json!({"reason":"group_tree_mismatch", "planned":part.tree, "now":staged}),
            ),
        );
    }
    Ok(())
}

/// Match the full set key, including toolchain and install configuration.
/// No workspace switch, proposal approval or speculative installation.
fn dependencies(
    ctx: &Ctx,
    name: &RepoName,
    dir: &Path,
    expected: Option<&DepsSetId>,
) -> Result<PlanValidation> {
    let (cfg, git) = ctx.sessions.repo_handles(name)?;
    let deps = strata_deps::Ctx {
        repo: name,
        cfg,
        git,
        ..*ctx.deps
    };
    let wanted = strata_deps::facts_of(&deps, dir)?;
    let unavailable = |why: &str, hint: &str| {
        let message = format!("{name} cannot be checked with matching sealed dependencies. {hint}");
        StrataError::new(Code::Drift, message).with_detail(json!({
            "reason":"group_deps_unavailable", "why":why, "repo":name,
            "expected":expected, "needed":wanted.set, "inputs_hash":wanted.inputs_hash, "hint":hint,
        }))
    };
    let Some(id) = &wanted.set else {
        return Err(unavailable(
            "toolchain_unavailable",
            "Check the configured install tool and its version.",
        ));
    };
    if ctx.locks.sync_deps(name, cfg.sync.deps) == SyncDeps::Confirm {
        let open = strata_deps::open_proposals(ctx.store, Some(name))?;
        if let Some(q) = open
            .iter()
            .find(|q| q.state == ProposalState::Pending && &q.to == id)
        {
            let hint = format!(
                "A human must review git-strata deps approve {} before retrying.",
                q.id
            );
            let mut e = unavailable("confirmation_required", &hint);
            e.detail.as_mut().unwrap()["proposal"] = json!(q.id);
            return Err(e);
        }
    }
    if expected.is_some_and(|pinned| pinned != id) {
        return Err(unavailable(
            "drift",
            "Reconcile the dependency pin and prepare a new plan.",
        ));
    }
    let Some(set) = strata_deps::find_set(ctx.store, name, id)? else {
        return Err(unavailable(
            "missing",
            "Seal dependencies for exactly these install inputs with deps propose, then retry.",
        ));
    };
    if DepsFacts::from(&set) != wanted {
        return Err(unavailable(
            "drift",
            "The sealed set disagrees with the install inputs. Check the dependency store.",
        ));
    }
    // A tracked file at a dependency directory must never be overwritten.
    strata_deps::clone_into(ctx.store, &set, dir)?;
    Ok(PlanValidation {
        deps: set.id,
        inputs_hash: set.inputs_hash,
        checks_ran: 0,
        group_checks_ran: 0,
    })
}
