//! A strict flow starts with its tests, one review loop and a publish gate.
//! Only this prefix may earn evidence. A fix moves the cursor back to test 1
//! in the same durable write that invalidates the previous round.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

use serde_json::json;
use strata_handoff::{
    CandidateVersion, EVIDENCE_SCHEMA, FlowSnapshot, HandoffFile, Layout, RepoVersion,
    ReviewRequest, ReviewTarget, ReviewVerdict, ReviewVerdictStatus, StepStatus, Workspace,
    io_error,
};
use strata_types::{Code, FlowDiagnostics, PlanId, RepoName, SessionId, StrataError};

use super::{Attempted, CompletedStrict, Runner, StepFailure, record_mut};
use crate::envelope::{HumanGate, Judged, StepError};
use crate::exec::{Exit, Outcome};
use crate::run::{
    ActionRequired, Cursor, Evidence, LockScope, Phase, RunFile, Wait, corrupt, timestamp,
};
use crate::{Flow, Gate, Reason, Result, RunState, Step, StrictPublish, render_raw};

/// The host checks the source session and selectors against the daemon's
/// reply. It must refuse invalid, running or uncertain plans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub id: PlanId,
    pub repos: BTreeMap<RepoName, RepoVersion>,
    pub state: PlanState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanState {
    Ready,
    Partial,
    Done,
}

pub(super) fn protected(flow: &Flow, index: u8) -> bool {
    flow.strict_publish
        .as_ref()
        .is_some_and(|s| s.protects(index))
}

pub(super) fn initialize(flow: &Flow, file: &mut RunFile) -> Result<()> {
    if flow.strict_publish.is_some() {
        file.schema_version = EVIDENCE_SCHEMA;
        file.cursor.review_round = Some(1);
    }
    check_progress(flow, file)
}

/// A missing test record must fail just like a nonzero exit, even when the
/// cursor or the enclosing run says the review or publication has finished.
pub(super) fn check_progress(flow: &Flow, file: &RunFile) -> Result<()> {
    crate::validate::strict_flow(flow, &file.skip)?;
    if (file.schema_version == EVIDENCE_SCHEMA) != flow.strict_publish.is_some() {
        return Err(corrupt("strict flow and run schema do not match"));
    }
    let Some(strict) = &flow.strict_publish else {
        return Ok(());
    };
    let review = flow.steps[strict.review_index()]
        .review_loop
        .as_ref()
        .unwrap();
    let cursor = &file.cursor;
    let current = usize::from(cursor.step) - 1;
    let completed = current + usize::from(cursor.phase == Phase::Done);
    let round = cursor.review_round;
    if file.session.is_none()
        || file.flow != flow.name
        || flow
            .steps
            .get(current)
            .is_none_or(|s| s.name != cursor.name)
        || (strict.protects(cursor.step)
            && !round.is_some_and(|r| (1..=review.max_rounds).contains(&r)))
    {
        return Err(corrupt("invalid strict flow cursor or session"));
    }
    let Some(evidence) = &file.evidence else {
        return if completed == 0 && !matches!(cursor.phase, Phase::Running | Phase::Gate) {
            Ok(())
        } else {
            Err(corrupt("strict flow is missing its candidate"))
        };
    };
    if evidence.run_id != file.run_id
        || evidence.scope != review.scope
        || !(1..=review.max_rounds).contains(&evidence.round)
        || (strict.protects(cursor.step) && round != Some(evidence.round))
        || !evidence.version.repos.keys().eq(strict.paths.keys())
    {
        return Err(corrupt(
            "candidate does not match the strict run, round, scope or repos",
        ));
    }
    let required = completed.min(strict.review_index() + 2);
    for (i, step) in flow.steps.iter().take(required).enumerate() {
        if !file.steps.get(i).is_some_and(|r| {
            usize::from(r.index) == i + 1
                && r.name == step.name
                && r.status == StepStatus::Ok
                && r.attempts > 0
                && r.error.is_none()
                && r.signal.is_none()
                && r.evidence.as_ref() == Some(evidence)
                && (i >= strict.review_index() || r.exit == Some(0))
        }) {
            return Err(corrupt(
                "required step lacks passing evidence for this candidate",
            ));
        }
    }
    Ok(())
}

pub(super) fn next_attempt(file: &RunFile, index: u8) -> u32 {
    file.steps
        .iter()
        .find(|s| s.index == index)
        .map_or(1, |s| s.attempts.saturating_add(1))
}

fn candidate_root(layout: &Layout, version: &CandidateVersion) -> PathBuf {
    layout.flow().join(version.plan_id.as_str())
}

fn review_target(layout: &Layout, session: &SessionId, version: &CandidateVersion) -> ReviewTarget {
    let inputs = candidate_root(layout, version).join("inputs");
    let repos = version
        .repos
        .keys()
        .map(|repo| {
            (
                repo.clone(),
                Workspace {
                    workspace: inputs.join("src").join(repo.as_str()),
                },
            )
        })
        .collect();
    ReviewTarget {
        session: session.clone(),
        repos,
        diff_hint: inputs.join("diff.json").to_string_lossy().into_owned(),
    }
}

fn matches_request(layout: &Layout, session: &SessionId, e: &Evidence, r: &ReviewRequest) -> bool {
    r.run_id == e.run_id
        && r.round == e.round
        && r.scope == e.scope
        && r.version.as_ref() == Some(&e.version)
        && review_target(layout, session, &e.version) == r.target
}

fn matches_verdict(
    saved: Option<&str>,
    e: &Evidence,
    v: &ReviewVerdict,
    status: ReviewVerdictStatus,
) -> bool {
    v.status == status
        && v.run_id == e.run_id
        && v.round == e.round
        && v.scope == e.scope
        && v.version.as_ref() == Some(&e.version)
        && saved.is_some_and(|text| serde_json::to_string(v).is_ok_and(|s| s == text))
}

/// Reuse the gate's candidate comparisons. The additional requirements
/// below apply only to historical evidence, never to a running flow.
pub(super) fn completed(
    layout: &Layout,
    snapshot: FlowSnapshot<RunFile>,
) -> Result<CompletedStrict> {
    let invalid = || corrupt("incomplete strict flow evidence");
    let file = snapshot.run;
    let completed_at = file.completed_at()?;
    let flow = crate::run::decode_frozen(&snapshot.resolved)?;
    if snapshot.manifest.session != file.session
        || snapshot.manifest.flow.as_ref() != Some(&file.flow)
        || flow.schema_version != crate::SCHEMA_VERSION
        || usize::from(file.cursor.step) != flow.steps.len()
        || file.steps.len() != flow.steps.len()
        || file.cursor.attempt == 0
    {
        return Err(invalid());
    }
    check_progress(&flow, &file).map_err(|_| invalid())?;
    let strict = flow.strict_publish.ok_or_else(invalid)?;
    let session = file.session.ok_or_else(invalid)?;
    let evidence = file.evidence.ok_or_else(invalid)?;
    let review = strict.review_index();
    let mut names = BTreeSet::new();
    for (i, (step, record)) in flow.steps.iter().zip(&file.steps).enumerate() {
        if !names.insert(&step.name)
            || usize::from(record.index) != i + 1
            || record.name != step.name
            || (record.index == file.cursor.step
                && record.status == StepStatus::Ok
                && record.attempts != file.cursor.attempt)
        {
            return Err(invalid());
        }
        if i > review + 1 {
            // Ordinary tail steps can be skipped. They never earn evidence.
            if !matches!(record.status, StepStatus::Ok | StepStatus::Skipped)
                || record.evidence.is_some()
            {
                return Err(invalid());
            }
            continue;
        }
        let reason = record.reason.as_deref();
        if record.started.is_none()
            || record.ended.is_none()
            || (i <= review && !matches!(reason, None | Some("rerun_after_human")))
            || (i >= review && record.exit.is_some())
            || (i == review + 1 && reason != Some("plan_done"))
        {
            return Err(invalid());
        }
    }
    if (!strict.protects(file.cursor.step) && file.cursor.review_round.is_some())
        || flow.steps[review]
            .review_loop
            .as_ref()
            .is_none_or(|r| r.max_rounds > 5)
        || !matches_request(layout, &session, &evidence, &snapshot.request)
        || !matches_verdict(
            file.verdict.as_deref(),
            &evidence,
            &snapshot.verdict,
            ReviewVerdictStatus::Approved,
        )
        || snapshot.verdict.blocking != 0
    {
        return Err(invalid());
    }
    Ok(CompletedStrict {
        session,
        evidence,
        paths: strict.paths,
        completed_at,
    })
}

fn drift() -> StrataError {
    StrataError::new(Code::Drift, "the candidate no longer matches its evidence")
        .with_detail(json!({"reason":"candidate_changed"}))
}

fn changed_inputs(
    error: &StrataError,
    file: &RunFile,
    env: Option<&BTreeMap<String, String>>,
) -> FlowDiagnostics {
    let mut d = FlowDiagnostics::default();
    let Some(detail) = &error.detail else {
        return d;
    };
    let mut budget = 4096;
    for path in detail["changed_paths"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(detail.get("path"))
        .filter_map(|v| v.as_str())
        .filter(|p| !std::path::Path::new(p).is_absolute())
        .take(20)
    {
        let path = crate::clean_text(path);
        let mut values = file
            .vars
            .values()
            .chain(env.into_iter().flat_map(crate::envelope::private_values));
        let path = if env.is_none()
            || values.any(|v| {
                let v = crate::clean_text(v);
                !v.is_empty()
                    && (path.split('/').any(|part| part == v)
                        || (v.len() >= 4 && path.contains(&v)))
            }) {
            "[redacted]".to_owned()
        } else {
            strata_types::redact::path(&path)
        };
        if path.len() > budget {
            break;
        }
        budget -= path.len();
        d.changed_paths.push(path);
    }
    d.changed_path_count = detail["changed_path_count"]
        .as_u64()
        .map(|n| n as usize)
        .or_else(|| (!d.changed_paths.is_empty()).then_some(d.changed_paths.len()));
    d
}

pub(super) fn change_summary(d: &FlowDiagnostics, exit: Option<Exit>) -> String {
    let mut summary = String::from("Candidate inputs changed");
    match exit {
        Some(Exit::Code(n)) => summary.push_str(&format!(" (exit {n})")),
        Some(Exit::Signal(n)) => summary.push_str(&format!(" (signal {n})")),
        None => {}
    }
    summary.push_str(". Write generated files to $STRATA_FLOW_OUTPUT_DIR.");
    if let Some(count) = d.changed_path_count {
        let paths = d.changed_paths.join(", ");
        if count == 1 {
            summary.push_str(&format!(" The changed path is {paths}."));
        } else {
            summary.push_str(&format!(" The {count} changed paths include {paths}."));
        }
    }
    summary
}

impl Runner<'_, '_> {
    pub(super) fn candidate_root(&self, version: &CandidateVersion) -> PathBuf {
        candidate_root(&self.context.layout, version)
    }

    // An earlier child may have inherited different values, even when the
    // same names still resolve. Only saved bindings can explain old paths.
    fn prior_input_env(&self, index: u8) -> Option<BTreeMap<String, String>> {
        let step = &self.flow.steps[usize::from(index) - 1];
        let mut env = self.flow.env.clone();
        env.extend(step.env.clone());
        if let Some(review) = &step.review_loop {
            env.extend(review.review.env.clone());
        }
        let inherited = std::cell::Cell::new(false);
        for value in env.values_mut() {
            *value = crate::template::render_env(value, &self.file().vars, &|_| {
                inherited.set(true);
                None
            })
            .ok()?;
        }
        (!inherited.get()).then_some(env)
    }

    // The publish gate is running now, through the host rather than a child.
    fn publish_env(&mut self, index: u8, step: &Step) -> Option<BTreeMap<String, String>> {
        if self.flow.env.is_empty() && step.env.is_empty() {
            return Some(BTreeMap::new());
        }
        let vars = self.step_vars(index, step).ok()?;
        self.child_env(index, step, &vars).ok()
    }

    /// There is no candidate yet. Use the source context, as for a pre-wait.
    /// Only the copy sent to prepare is rendered. Resume uses the pinned plan.
    fn publish_request(&mut self) -> Result<StrictPublish> {
        let mut strict = self.flow.strict_publish.clone().unwrap();
        if strict.message.is_none() && strict.message_for.is_empty() {
            return Ok(strict);
        }
        let templates = strict.message.iter().chain(strict.message_for.values());
        let mut vars = self.source_vars(templates)?;
        if let Some(message) = &mut strict.message {
            *message = render_raw(message, &vars)?;
        }
        for (repo, message) in &mut strict.message_for {
            vars.insert("repo".into(), repo.to_string());
            if super::names_root(message, "repo_dir") || super::names_root(message, "repo_main") {
                let paths = self.engine.host.repo_paths(repo)?;
                vars.insert(
                    "repo_dir".into(),
                    paths.workspace.to_string_lossy().into_owned(),
                );
                vars.insert(
                    "repo_main".into(),
                    paths.main.to_string_lossy().into_owned(),
                );
            }
            *message = render_raw(message, &vars)?;
        }
        Ok(strict)
    }

    fn capture_plan(&mut self) -> Result<Evidence> {
        let strict = self.publish_request()?;
        let session = self
            .store
            .file()
            .session
            .as_ref()
            .ok_or_else(|| corrupt("missing session"))?;
        let plan = self.engine.host.prepare_plan(session, &strict)?;
        if plan.state != PlanState::Ready || !plan.repos.keys().eq(strict.paths.keys()) {
            return Err(drift());
        }
        // Never reuse an export, even if a runner died before recording it.
        let root = self.context.layout.flow().join(plan.id.as_str());
        DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(io_error)?;
        let inputs = self.engine.host.materialize(&plan, &root)?;
        let review = self.flow.steps[strict.review_index()]
            .review_loop
            .as_ref()
            .unwrap();
        Ok(Evidence {
            run_id: self.run_id().clone(),
            round: self
                .file()
                .cursor
                .review_round
                .ok_or_else(|| corrupt("missing strict round"))?,
            scope: review.scope.clone(),
            version: CandidateVersion {
                plan_id: plan.id,
                repos: plan.repos,
                inputs,
            },
        })
    }

    fn verify_plan(&mut self, evidence: &Evidence) -> Result<PlanState> {
        let strict = self.flow.strict_publish.as_ref().unwrap();
        let session = self
            .store
            .file()
            .session
            .as_ref()
            .ok_or_else(|| corrupt("missing session"))?;
        let version = &evidence.version;
        let plan = self
            .engine
            .host
            .fetch_plan(&version.plan_id, session, strict)?;
        if plan.id != version.plan_id || plan.repos != version.repos {
            return Err(drift());
        }
        Ok(plan.state)
    }

    fn verify_inputs(&mut self, version: &CandidateVersion) -> Result<()> {
        let root = self.candidate_root(version);
        self.engine.host.verify_candidate(&root, version)
    }

    pub(super) fn strict_target(&self, version: &CandidateVersion) -> Result<ReviewTarget> {
        let session = self
            .file()
            .session
            .as_ref()
            .ok_or_else(|| corrupt("missing session"))?;
        Ok(review_target(&self.context.layout, session, version))
    }

    pub(super) fn request_matches(&self, e: &Evidence) -> bool {
        let Ok(paths) = self.context.layout.review(e.round, &e.scope) else {
            return false;
        };
        let Some(session) = &self.file().session else {
            return false;
        };
        ReviewRequest::read(&paths.request())
            .is_ok_and(|r| matches_request(&self.context.layout, session, e, &r))
    }

    fn recorded_review(&self, e: &Evidence, status: ReviewVerdictStatus) -> bool {
        let Ok(paths) = self.context.layout.review(e.round, &e.scope) else {
            return false;
        };
        let Ok(v) = ReviewVerdict::read(&paths.verdict()) else {
            return false;
        };
        matches_verdict(self.file().verdict.as_deref(), e, &v, status) && self.request_matches(e)
    }

    pub(super) fn rewind_tests(&mut self, round: u8) -> Result<()> {
        let first = self.flow.steps[0].name.clone();
        self.resumed = None;
        self.after_human = false;
        self.gate_rerun = None;
        self.plan_rerun = false;
        let previous = self.update(|file| {
            let previous = file.evidence.take();
            file.wait = None;
            file.verdict = None;
            file.locks.retain(|lock| lock.scope == LockScope::Flow);
            for record in &mut file.steps {
                record.evidence = None;
                record.status = StepStatus::Pending;
                record.set_exit(None);
                record.reason = Some("invalidated".into());
                record.ended = None;
                record.error = None;
            }
            file.cursor = Cursor {
                name: first,
                step: 1,
                attempt: next_attempt(file, 1),
                phase: Phase::Pending,
                pgid: None,
                review_round: Some(round),
            };
            previous
        })?;
        if let Some(previous) = previous.filter(|e| e.round == round) {
            self.withdraw_review(&previous);
        }
        Ok(())
    }

    /// A dirty command never earns a pass, including if it exited zero or
    /// left an approved verdict. Rebuild in a fresh directory. Park before
    /// running the command again: a persistent writer must not spin.
    fn discard(
        &mut self,
        index: u8,
        error: StrataError,
        exit: Option<Exit>,
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<Attempted> {
        let round = self
            .file()
            .cursor
            .review_round
            .ok_or_else(|| corrupt("missing strict round"))?;
        let mut diagnostics = changed_inputs(&error, self.file(), env);
        diagnostics.plan_id = self
            .file()
            .evidence
            .as_ref()
            .map(|e| e.version.plan_id.clone());
        let mut summary = change_summary(&diagnostics, exit);
        summary.push_str(" Resume to rerun all required tests.");
        self.rewind_tests(round)?;
        let rebuilt = self.capture_plan();
        let mut failure = StepError::of_error(rebuilt.as_ref().err().unwrap_or(&error));
        if rebuilt.is_ok() {
            // A filesystem error can repeat the unfiltered absolute path.
            // Only the bounded, masked path list belongs in the notice.
            failure.message = crate::envelope::Message::Text(drift().message);
        }
        let mut info = self.stop_info(Some(index), summary, self.resume_action());
        info.diagnostics = Some(diagnostics);
        let name = &self.flow.steps[usize::from(index) - 1].name;
        let ended = timestamp(self.engine.clock.now());
        self.stop(
            RunState::Parked,
            Some(Reason::StepFailed),
            false,
            info,
            None,
            |file| {
                file.evidence = rebuilt.ok();
                let record = record_mut(file, index, name);
                record.status = StepStatus::Failed;
                record.reason = Some("candidate_changed".into());
                record.set_exit(exit);
                record.ended = Some(ended);
                record.error = Some(failure);
            },
        )?;
        Ok(Attempted::Settled)
    }

    pub(super) fn check_command_inputs(
        &mut self,
        index: u8,
        attempt: u32,
        outcome: &Outcome,
        judged: &Judged,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<Attempted>> {
        if matches!(
            judged,
            Judged::Interrupted
                | Judged::Corrupt(_)
                | Judged::Human(HumanGate {
                    reason: Reason::OutcomeUnknown,
                    ..
                })
        ) {
            // Interrupts, corruption and unknown outcomes take precedence.
            // They award no evidence. Recheck inputs before any retry.
            return Ok(None);
        }
        let evidence = self
            .file()
            .evidence
            .clone()
            .ok_or_else(|| corrupt("missing candidate"))?;
        let changed = self.verify_inputs(&evidence.version).err();
        if outcome.group_left || outcome.pipes_open || changed.is_some() {
            return self
                .discard(
                    index,
                    changed.unwrap_or_else(drift),
                    outcome.exit,
                    Some(env),
                )
                .map(Some);
        }
        if self.flow.steps[usize::from(index) - 1]
            .review_loop
            .is_some()
            && !self.request_matches(&evidence)
        {
            let failure = StepFailure {
                reason: "verdict_missing",
                error: None,
            };
            self.record_failure(index, attempt, &failure, None)?;
            return Ok(Some(Attempted::Failed(failure)));
        }
        Ok(None)
    }

    pub(super) fn strict_before(
        &mut self,
        index: u8,
        step: &Step,
        attempt: u32,
    ) -> Result<Option<Attempted>> {
        check_progress(self.flow, self.file())?;
        let publish = step.gate == Some(Gate::Publish);
        let evidence = match &self.file().evidence {
            Some(e) => e.clone(),
            None => match self.capture_plan() {
                Ok(e) => {
                    self.update(|file| file.evidence = Some(e.clone()))?;
                    e
                }
                Err(err) => {
                    return self
                        .strict_failure(index, attempt, "plan_prepare_failed", err)
                        .map(Some);
                }
            },
        };
        let state = match self.verify_plan(&evidence) {
            Ok(state) => state,
            Err(err) if publish && err.code == Code::Unknown => {
                return self
                    .publish_wait(
                        index,
                        step,
                        &evidence.version.plan_id,
                        Reason::OutcomeUnknown,
                    )
                    .map(Some);
            }
            Err(err) => {
                if !publish
                    && err.code == Code::Drift
                    && err
                        .detail
                        .as_ref()
                        .is_some_and(|d| d["why"] == "source_changed")
                    && (self.after_human || self.resumed.is_some())
                {
                    // A human fixed the source during a wait. Even the same
                    // round must now start over, including every test.
                    let mut round = evidence.round;
                    if step
                        .review_loop
                        .as_ref()
                        .is_some_and(|r| round < r.max_rounds)
                        && self.recorded_review(&evidence, ReviewVerdictStatus::ChangesRequested)
                    {
                        // The fix wrote to the session before it stopped.
                        // Charge that fix against the same round limit.
                        round += 1;
                    }
                    self.rewind_tests(round)?;
                    return Ok(Some(Attempted::Settled));
                }
                return self
                    .strict_failure(index, attempt, "plan_invalid", err)
                    .map(Some);
            }
        };
        if let Err(error) = self.verify_inputs(&evidence.version) {
            if state != PlanState::Ready {
                // A delivered repo must keep its claim even if its local
                // review directory was removed during recovery.
                return self
                    .strict_failure(index, attempt, "candidate_changed", error)
                    .map(Some);
            }
            let env = self.prior_input_env(index);
            return self.discard(index, error, None, env.as_ref()).map(Some);
        }
        if publish {
            if !self.recorded_review(&evidence, ReviewVerdictStatus::Approved) {
                return self
                    .strict_failure(index, attempt, "verdict_missing", drift())
                    .map(Some);
            }
            if self.stop_before_attempt(index, step)? {
                return Ok(Some(Attempted::Settled));
            }
            return self
                .publish_gate(index, step, attempt, &evidence, state)
                .map(Some);
        }
        if state != PlanState::Ready {
            return self
                .strict_failure(index, attempt, "plan_invalid", drift())
                .map(Some);
        }
        // Exporting and verification can take long enough to cross a cutoff
        // or lose a lease. Never start a command after either.
        Ok(self
            .stop_before_attempt(index, step)?
            .then_some(Attempted::Settled))
    }

    pub(super) fn before_fix(
        &mut self,
        index: u8,
        step: &Step,
        attempt: u32,
    ) -> Result<Option<Attempted>> {
        if let Some(over) = self.strict_before(index, step, attempt)? {
            return Ok(Some(over));
        }
        if self
            .file()
            .evidence
            .as_ref()
            .is_some_and(|e| self.recorded_review(e, ReviewVerdictStatus::ChangesRequested))
        {
            return Ok(None);
        }
        self.strict_failure(index, attempt, "verdict_missing", drift())
            .map(Some)
    }

    fn strict_failure(
        &mut self,
        index: u8,
        attempt: u32,
        reason: &'static str,
        error: StrataError,
    ) -> Result<Attempted> {
        let step = &self.flow.steps[usize::from(index) - 1];
        if error.code == Code::Corrupt {
            self.fail(
                Reason::CorruptState,
                Some(index),
                "strict publish state is corrupt".into(),
                |file| {
                    file.cursor.phase = Phase::Pending;
                    let record = record_mut(file, index, &step.name);
                    record.status = StepStatus::Failed;
                    record.set_exit(None);
                    record.reason = Some(reason.into());
                    record.error = Some(StepError::of_error(&error));
                },
            )?;
            return Ok(Attempted::Settled);
        }
        let mut reported = StepError::of_error(&error);
        if reason == "candidate_changed" {
            let env = self.prior_input_env(index);
            reported.message = crate::envelope::Message::Candidate(Box::new(changed_inputs(
                &error,
                self.file(),
                env.as_ref(),
            )));
        }
        if error.code == Code::CheckFailed
            && let Some(detail) = error.detail
        {
            reported.detail = serde_json::from_value(detail).ok();
            // A publish gate runs through the host, without the ordinary
            // child envelope. Apply the same masking before saving or logging.
            if let Some(check) = &mut reported.detail {
                match self.publish_env(index, step) {
                    Some(env) => check.mask_values(
                        crate::envelope::private_values(&env).chain(self.file().vars.values()),
                    ),
                    None => {
                        check.command = "[redacted]".into();
                        check.output_tail = "[redacted]".into();
                        check.spawn_error = None;
                    }
                }
            }
        }
        let exit = reported.detail.as_ref().and_then(|d| {
            d.exit_code
                .map(Exit::Code)
                .or_else(|| d.signal.map(Exit::Signal))
        });
        if let Ok((_, log)) = self.step_files(index, step, attempt) {
            log.separator(&format!(
                "{} attempt {attempt} {reason} ({})",
                step.name,
                reported.reason.as_deref().unwrap_or(&reported.code)
            ));
            if let Some(check) = &reported.detail {
                log.append(format!("{}\n", json!(check)).as_bytes());
            }
        }
        let failure = StepFailure {
            reason,
            error: Some(reported),
        };
        self.record_failure(index, attempt, &failure, exit)?;
        Ok(Attempted::Failed(failure))
    }

    fn publish_gate(
        &mut self,
        index: u8,
        step: &Step,
        attempt: u32,
        evidence: &Evidence,
        state: PlanState,
    ) -> Result<Attempted> {
        let started = timestamp(self.engine.clock.now());
        let id = &evidence.version.plan_id;
        // Persist intent before a daemon call can commit. B5 status, never
        // NoCommit or a user's --skip, resolves a lost successful response.
        self.update(|file| {
            file.wait = None;
            file.cursor.phase = Phase::Running;
            let r = record_mut(file, index, &step.name);
            r.attempts = attempt;
            r.status = StepStatus::Pending;
            r.reason = None;
            r.error = None;
            r.set_exit(None);
            r.ended = None;
            r.started.get_or_insert(started);
        })?;
        if state != PlanState::Done {
            let result = self.engine.host.execute_plan(id, self.after_human);
            if let Err(err) = result {
                let reason = match err.code {
                    Code::NotTty => Reason::NotTty,
                    Code::NotConfirmed => Reason::NotConfirmed,
                    Code::Unknown => Reason::OutcomeUnknown,
                    Code::Unsupported
                        if err.detail.as_ref().is_some_and(|d| {
                            matches!(
                                d["reason"].as_str(),
                                Some("not_interactive" | "passcode_not_set" | "cannot_evaluate")
                            )
                        }) =>
                    {
                        Reason::ConfirmUnavailable
                    }
                    _ => return self.strict_failure(index, attempt, "publish_failed", err),
                };
                return self.publish_wait(index, step, id, reason);
            }
            if !matches!(self.verify_plan(evidence), Ok(PlanState::Done)) {
                return self.publish_wait(index, step, id, Reason::OutcomeUnknown);
            }
        }
        self.complete_step(index, step, Some("plan_done"), None, Vec::new(), None)?;
        Ok(Attempted::Settled)
    }

    fn publish_wait(
        &mut self,
        index: u8,
        step: &Step,
        id: &PlanId,
        reason: Reason,
    ) -> Result<Attempted> {
        let inspect = reason == Reason::OutcomeUnknown;
        let resume = self.resume_command();
        let status = format!("git-strata publish status {id}");
        let command = if inspect {
            status.clone()
        } else {
            resume.clone()
        };
        let gate = if inspect { "inspect" } else { "publish" }.to_owned();
        let summary = if inspect {
            format!(
                "inspect plan {id} before resuming with --rerun {}",
                step.name
            )
        } else {
            format!("resume in a terminal to confirm plan {id}")
        };
        let info = self.stop_info(
            Some(index),
            summary,
            ActionRequired {
                command: Some(command.clone()),
                resume: (!inspect).then_some(resume),
                see: Some(status),
                gate: Some(gate.clone()),
            },
        );
        let wait = Wait {
            reason,
            gate: Some(gate),
            commands: vec![command],
            proposals: Vec::new(),
            since: timestamp(self.engine.clock.now()),
        };
        let quiet = self.gate_rerun == Some(reason);
        self.stop(
            RunState::WaitingHuman,
            Some(reason),
            quiet,
            info,
            Some(wait),
            |file| {
                file.cursor.phase = Phase::Gate;
                let r = record_mut(file, index, &step.name);
                r.status = StepStatus::Blocked;
                r.reason = Some(reason.as_str().into());
            },
        )?;
        Ok(Attempted::Settled)
    }
}
