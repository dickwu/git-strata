//! Join a completed strict round to retained delivery facts. Never run a
//! plan, settle a claim, reopen a session or publish an edition here.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::MetadataExt;

use serde::Deserialize;
use serde_json::{Value, json};
use strata_flow::runner::{CompletedStrict, completed_strict};
use strata_publish::selection::at_or_under;
use strata_publish::strict::INTERRUPTED;
use strata_publish::{Place, place_of};
use strata_store::{PublishPhase, PublishRecord};
use strata_types::{
    Batch, Code, CommitOid, PlanId, PlanLanded, PlanRepo, PlanRepoResult, PlanStep, PlanSteps,
    PublishPlan, PushOutcome, RepoName, RunId, SessionId, StrataError,
};

use super::progress::{self, State};
use super::show;
use crate::Result;
use crate::catalog::Catalog;
use crate::handlers::{git_of, refresh_refused, with_unsent};
use crate::memory::Binding;
use crate::memory::format::{self, Evidence, Outcome, Projection};
use crate::startup::{Core, check_realpath};

type Bindings = BTreeMap<RepoName, Binding>;
type Projections = BTreeMap<RepoName, Projection>;

fn error(code: Code, reason: &str) -> StrataError {
    StrataError::new(code, "strict delivery could not be verified")
        .with_detail(json!({"reason":reason}))
}

fn missing() -> StrataError {
    error(Code::Corrupt, "memory_evidence_missing")
}

fn changed() -> StrataError {
    error(Code::Drift, "memory_changed")
}

// Store, Git and handoff errors can contain private source data.
fn source_error(e: StrataError) -> StrataError {
    match e.code {
        Code::Busy => error(Code::Busy, "memory_locked"),
        Code::Drift => changed(),
        Code::Unknown => error(Code::Unknown, "memory_io"),
        _ => missing(),
    }
}

impl Core {
    /// The worker supplies its pinned data directory and the bindings captured
    /// at prepare. Only the applied root determines where to look for a run.
    /// A failed, canceled or superseded run has nothing to project.
    pub fn verified_memory(
        &self,
        root: &File,
        run: &RunId,
        session: &SessionId,
        plan: &PlanId,
        bindings: &Bindings,
    ) -> Result<Option<Projections>> {
        let _pin = self.admit();
        let catalog = self.snapshot().map_err(source_error)?;
        check_root(self, catalog, root)?;
        let flow = completed_strict(self.store.root(), run, session, plan).map_err(source_error)?;
        check_root(self, catalog, root)?;
        let Some(flow) = flow else {
            return Ok(None);
        };
        // Both handoff locks are gone before the first store lookup.
        deliverables(self, catalog, root, &flow, bindings).map(Some)
    }

    /// Exercise the store join independently of the handoff codecs.
    #[cfg(feature = "test-seams")]
    pub fn memory_delivery_for_test(
        &self,
        flow: &CompletedStrict,
        bindings: &Bindings,
    ) -> Result<Projections> {
        let _pin = self.admit();
        let root = strata_apfs::open_root(self.store.root())?;
        deliverables(self, self.snapshot()?, &root, flow, bindings)
    }
}

fn check_root(core: &Core, catalog: &Catalog, root: &File) -> Result<()> {
    let path = &catalog.config.paths.root;
    if path != core.store.root() || !std::ptr::eq(catalog, core.catalog.current()) {
        return Err(changed());
    }
    let held = root.metadata().map_err(|_| changed())?;
    let live = strata_apfs::open_root(path)
        .map_err(|_| changed())?
        .metadata()
        .map_err(|_| changed())?;
    if (held.dev(), held.ino()) != (live.dev(), live.ino()) {
        return Err(changed());
    }
    Ok(())
}

// A session may already have auto-closed. Recheck the checkout and common
// directory themselves, including a replacement at an unchanged path.
fn check_bindings(core: &Core, catalog: &Catalog, bindings: &Bindings) -> Result<()> {
    let identity = || error(Code::Drift, "memory_identity");
    for (name, binding) in bindings {
        if catalog.gits.binding(name) != Some(binding) {
            return Err(identity());
        }
        let path = &catalog.config.repos.get(name).ok_or_else(identity)?.path;
        check_realpath(name, path).map_err(|_| identity())?;
        let live = (core.open_git)(path).map_err(|_| identity())?;
        if live.repo_id() != catalog.gits[name].repo_id()
            || Binding::capture(&live).as_ref() != Some(binding)
        {
            return Err(identity());
        }
    }
    Ok(())
}

/// The same selector union as the CLI candidate adapter, using the full
/// stored batches and diff. A landed-only repo cannot be a candidate.
fn matches_flow(plan: &PublishPlan, flow: &CompletedStrict, bindings: &Bindings) -> bool {
    let version = &flow.evidence.version;
    if plan.repos.is_empty()
        || plan.repos.len() != bindings.len()
        || !version.repos.keys().eq(bindings.keys())
        || !flow.paths.keys().eq(bindings.keys())
    {
        return false;
    }
    let mut remaining = BTreeMap::new();
    for repo in &plan.repos {
        let Some(trees) = version.repos.get(&repo.repo) else {
            return false;
        };
        let mut paths = flow.paths[&repo.repo].iter().collect::<BTreeSet<_>>();
        if repo.tree != trees.tree
            || repo.target.base_tree != trees.base_tree
            || repo.batches.is_empty()
            || repo.diff.is_empty()
        {
            return false;
        }
        for batch in &repo.batches {
            if batch.session != flow.session
                || batch.paths.is_empty()
                || batch.paths.iter().any(|p| !paths.remove(p))
            {
                return false;
            }
        }
        if remaining.insert(&repo.repo, paths).is_some() {
            return false;
        }
    }
    for landed in &plan.landed {
        if landed.session != flow.session
            || !remaining
                .get_mut(&landed.repo)
                .is_some_and(|paths| paths.remove(&landed.path))
        {
            return false;
        }
    }
    remaining.values().all(BTreeSet::is_empty)
}

/// Store reads are separate transactions. Check the same facts again around
/// progress and Git reads, including rows for the already-landed selectors.
#[derive(PartialEq, Eq)]
struct Facts {
    plan: PublishPlan,
    claims: Vec<PlanRepoResult>,
    rows: BTreeMap<u64, PublishRecord>,
}

impl Facts {
    fn read(core: &Core, id: &PlanId) -> Result<Self> {
        let plan = core
            .store
            .publish_plan(id)
            .map_err(source_error)?
            .ok_or_else(missing)?;
        let claims = core.store.plan_results(id).map_err(source_error)?;
        if claims.len() != plan.repos.len() {
            return Err(missing());
        }
        let ids = claims
            .iter()
            .map(|c| c.publish)
            .chain(plan.landed.iter().map(|l| l.publish));
        let mut rows = BTreeMap::new();
        for id in ids {
            if let std::collections::btree_map::Entry::Vacant(slot) = rows.entry(id) {
                let row = core
                    .store
                    .publish_record(id)
                    .map_err(source_error)?
                    .filter(|row| row.phase == PublishPhase::Done)
                    .ok_or_else(missing)?;
                slot.insert(row);
            }
        }
        Ok(Self { plan, claims, rows })
    }
}

fn deliverables(
    core: &Core,
    catalog: &Catalog,
    root: &File,
    flow: &CompletedStrict,
    bindings: &Bindings,
) -> Result<Projections> {
    let evidence = &flow.evidence;
    let id = &evidence.version.plan_id;
    let idle = || {
        if core.running_plans.holds(id) {
            return Err(error(Code::Busy, "memory_locked"));
        }
        Ok(())
    };
    idle()?;
    let facts = Facts::read(core, id)?;
    let plan = &facts.plan;
    if !matches_flow(plan, flow, bindings) {
        return Err(missing());
    }
    check_bindings(core, catalog, bindings)?;
    let progress = progress::of(core, plan, false).map_err(source_error)?;
    if show::state(&progress, false) != "done" {
        return Err(missing());
    }
    verify_landed(core, &facts)?;
    let mut verified = Vec::new();
    for claim in &facts.claims {
        let repo = plan.repo(&claim.repo).ok_or_else(missing)?;
        let row = &facts.rows[&claim.publish];
        let commit = claim.commit.as_ref().ok_or_else(missing)?;
        let outcome = candidate(core, repo, claim, row, commit, progress[&repo.repo].state)?;
        verified.push((repo, commit, outcome));
    }
    check_bindings(core, catalog, bindings)?;
    if Facts::read(core, id)? != facts {
        return Err(changed());
    }
    idle()?;
    check_root(core, catalog, root)?;

    // No projection escapes (or is even rendered) until every repo passes.
    verified
        .into_iter()
        .map(|(repo, commit, outcome)| {
            let source = Evidence {
                run: &evidence.run_id,
                plan: id,
                round: evidence.round,
                scope: &evidence.scope,
                inputs: &evidence.version.inputs,
                commit,
                outcome,
                completed_at: flow.completed_at,
            };
            let projection = format::project(&bindings[&repo.repo], repo, &source)?;
            Ok((repo.repo.clone(), projection))
        })
        .collect()
}

fn candidate(
    core: &Core,
    repo: &PlanRepo,
    claim: &PlanRepoResult,
    row: &PublishRecord,
    commit: &CommitOid,
    state: State,
) -> Result<Outcome> {
    let steps = claim.steps;
    let stored = row.outcome.as_ref().ok_or_else(missing)?;
    if steps.commit != PlanStep::Done
        || steps.chain != PlanStep::Done
        || stored["plan"] != claim.plan.as_str()
        || row.group.batches != repo.group().batches
    {
        return Err(missing());
    }
    let batch = row.group.batches.first().ok_or_else(missing)?;
    let recorded = recorded_push(stored, batch, commit)?;
    verify_delivery(core, row, batch, recorded)?;
    let push = repo.rules.get("publish.push").and_then(Value::as_bool);
    use PlanStep::{Done, NotRequested, NotStarted, Rejected};
    match (push, state, recorded, steps.push) {
        (Some(false), State::Committed, NotRequested, NotRequested) => Ok(Outcome::Committed),
        (Some(true), State::Pushed, Done, Done)
        | (Some(true), State::Pushed, Rejected, Rejected | Done)
        | (Some(true), State::Pushed, NotStarted, NotStarted | Done) => Ok(Outcome::Pushed),
        _ => Err(missing()),
    }
}

/// A candidate can also have selectors split out by handlers::landed_content.
/// Require a recorded file under both this selector and the earlier batch's
/// selector. Their checkpoints can differ. Never reopen either workspace.
fn landed_batch<'a>(row: &'a PublishRecord, landed: &PlanLanded) -> Result<&'a Batch> {
    let stored = row.outcome.as_ref().ok_or_else(missing)?;
    let files = stored["paths"].as_array().ok_or_else(missing)?;
    row.group
        .batches
        .iter()
        .find(|b| {
            b.session == landed.session
                && b.repo == landed.repo
                && files.iter().filter_map(Value::as_str).any(|file| {
                    at_or_under(file, landed.path.as_str())
                        && b.paths.iter().any(|path| at_or_under(file, path.as_str()))
                })
        })
        .ok_or_else(missing)
}

fn verify_landed(core: &Core, facts: &Facts) -> Result<()> {
    let mut checked = BTreeSet::new();
    for landed in &facts.plan.landed {
        let row = &facts.rows[&landed.publish];
        let batch = landed_batch(row, landed)?;
        let stored = row.outcome.as_ref().ok_or_else(missing)?;
        let step = recorded_push(stored, batch, &landed.commit)?;
        // Prepare can already have seen a later landing. Verify it again,
        // asking Git only once for all the selectors of that publish.
        let later = matches!(step, PlanStep::Rejected | PlanStep::NotStarted)
            && landed.push == json!(PushOutcome::Pushed);
        if !later && landed.push != stored["push"] {
            return Err(missing());
        }
        if checked.insert(landed.publish) {
            verify_delivery(core, row, batch, step)?;
        }
    }
    Ok(())
}

/// A recovered row records the steps as they stood when it was closed.
/// Its delivery fields must agree with the original outcome in that row.
fn recorded_push(stored: &Value, batch: &Batch, commit: &CommitOid) -> Result<PlanStep> {
    if stored["repo"] != batch.repo.as_str() || stored["commit"] != commit.as_str() {
        return Err(missing());
    }
    let push = stored.get("push").ok_or_else(missing)?;
    let stopped = &stored["stopped"];
    let step = if stopped.is_null() && push.is_null() {
        PlanStep::NotRequested
    } else if stopped.is_null() && push == &json!(PushOutcome::Pushed) {
        PlanStep::Done
    } else if stopped == Code::PushRefused.as_str()
        && push["kind"] == "Refused"
        && push["message"].is_string()
    {
        PlanStep::Rejected
    } else if stopped == INTERRUPTED && push.is_null() && stored.get("recovered").is_some() {
        PlanStep::NotStarted
    } else {
        return Err(missing());
    };
    if let Some(value) = stored.get("recovered") {
        let recovered = PlanSteps::deserialize(value).map_err(|_| missing())?;
        if recovered.commit != PlanStep::Done
            || recovered.chain != PlanStep::Done
            || recovered.push != step
        {
            return Err(missing());
        }
    }
    Ok(step)
}

/// The claim can have advanced to Done while the row still says Refused or
/// Interrupted. Require fresh read-only proof even for an advanced claim.
fn verify_delivery(core: &Core, row: &PublishRecord, batch: &Batch, step: PlanStep) -> Result<()> {
    match step {
        PlanStep::NotRequested => {
            // A local-only commit can have been dropped or sent since.
            // Only a surviving commit counts, and it still earns a local note.
            let git = git_of(core, &batch.repo).map_err(source_error)?;
            let place = place_of(&core.store, git, &batch.repo, row).map_err(source_error)?;
            if !matches!(place, Place::Chain { .. } | Place::Origin) {
                return Err(missing());
            }
        }
        PlanStep::Rejected | PlanStep::NotStarted => {
            let stored = row.outcome.as_ref().ok_or_else(missing)?;
            let entry =
                json!({"publish":row.group.id, "commit":stored["commit"], "push":stored["push"]});
            let now = refresh_refused(
                core,
                batch,
                with_unsent(entry, step == PlanStep::NotStarted),
            );
            if now["landed_later"] != true || now["push"] != json!(PushOutcome::Pushed) {
                return Err(missing());
            }
        }
        PlanStep::Done => (),
        _ => return Err(missing()),
    }
    Ok(())
}
