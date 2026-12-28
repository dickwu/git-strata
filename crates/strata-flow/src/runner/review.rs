//! `review_loop` steps (§4.8): rounds of `review`, a verdict, and `fix`.
//!
//! The only state a loop keeps is `cursor.review_round` and the files of
//! `reviews/r<round>-<scope>/`. A review starts by removing the round's old
//! `verdict.json` and `findings.md`, so a verdict on disk always belongs to
//! the round's latest review. Entering a round whose verdict asks for
//! changes with rounds left (after a cutoff, a failed `fix` or an interrupt
//! before or during it) runs `fix` again; any other verdict on disk means a
//! human came back to the loop, and the round is reviewed afresh.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;

use serde_json::json;
use strata_handoff::layout::{FINDINGS, ReviewPaths, VERDICT, review_dir_name};
use strata_handoff::{
    HandoffFile, PreviousReview, ReviewEntry, ReviewExpects, ReviewRequest, ReviewStatus,
    ReviewTarget, ReviewVerdict, ReviewVerdictStatus, SCHEMA_VERSION as HANDOFF_SCHEMA, StepStatus,
    Workspace,
};
use strata_types::{RunId, SessionId};

use super::{Acquired, Attempted, Runner, StepFailure, dir_label, exit_code, record_mut};
use crate::envelope::{HumanGate, Judged, StepError, judge, parse_envelope};
use crate::exec::{self, RunLog};
use crate::run::{
    ActionRequired, LockRecord, LockScope, LockState, Phase, Wait, directory, timestamp,
};
use crate::state::EVENT_REVIEW_BLOCKED;
use crate::{FailureAction, Reason, Result, ReviewCommand, ReviewLoop, RunState, Step};

/// What the review of one round decided.
enum Decided {
    Approved(String),
    /// `changes_requested` with rounds left.
    Fix(ReviewVerdict),
    /// `changes_requested` in the last round.
    Exhausted,
    Blocked(String),
}

/// How one inner command ended.
enum Ran {
    /// Exit status 0, or `NoCommit` on the rerun after a human.
    Done,
    /// The attempt is over: the run stopped, or it failed.
    Over(Attempted),
}

/// The step with an inner command in place of its own, so that the
/// variables, `cwd`, environment and timeout are those of `review` or `fix`.
fn inner_step(step: &Step, command: &ReviewCommand) -> Step {
    let mut env = step.env.clone();
    env.extend(command.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    Step {
        run: command.run.clone(),
        command: command.command.clone(),
        args: command.args.clone(),
        cwd: command.cwd.clone(),
        repo: command.repo.clone().or_else(|| step.repo.clone()),
        env,
        timeout_secs: command.timeout_secs.or(step.timeout_secs),
        review_loop: None,
        gate: None,
        capture: None,
        capture_mode: None,
        capture_after: Vec::new(),
        ..step.clone()
    }
}

fn status_name(status: ReviewVerdictStatus) -> &'static str {
    match status {
        ReviewVerdictStatus::Approved => "approved",
        ReviewVerdictStatus::ChangesRequested => "changes_requested",
        ReviewVerdictStatus::Blocked => "blocked",
    }
}

/// A verdict on disk for this round, or `None` if it is missing or not one
/// this run's review of this round could have written.
fn read_review(
    paths: &ReviewPaths,
    run: &RunId,
    round: u8,
    scope: &str,
) -> Option<(ReviewVerdict, String)> {
    let verdict = ReviewVerdict::read(&paths.verdict()).ok()?;
    if verdict.run_id != *run || verdict.round != round || verdict.scope != scope {
        return None;
    }
    let text = serde_json::to_string(&verdict).ok()?;
    Some((verdict, text))
}

fn remove(path: &std::path::Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

impl Runner<'_, '_> {
    /// One attempt of a review loop: the step lock around every round left.
    pub(super) fn review_attempt(
        &mut self,
        index: u8,
        step: &Step,
        review: &ReviewLoop,
        attempt: u32,
    ) -> Result<Attempted> {
        let Some(session) = self.file().session.clone() else {
            self.fail(
                Reason::EngineError,
                Some(index),
                "a review loop needs a session".into(),
                |_| {},
            )?;
            return Ok(Attempted::Settled);
        };
        let log = match self.step_files(index, step, attempt) {
            Ok((_, log)) => log,
            Err(_) => {
                self.fail(
                    Reason::EngineError,
                    Some(index),
                    "cannot prepare the step directory".into(),
                    |_| {},
                )?;
                return Ok(Attempted::Settled);
            }
        };
        let label = format!("{} attempt {attempt}", step.name);
        let lease = match &step.lock {
            None => None,
            Some(name) => {
                match self.acquire(name, LockScope::Step, Some(&step.name), step.lock_wait_secs) {
                    Acquired::Lease(lease) => Some((name.clone(), lease)),
                    Acquired::Interrupted => {
                        self.park(Reason::Interrupted, Some(index), |_| {})?;
                        return Ok(Attempted::Settled);
                    }
                    Acquired::Unavailable(_) => {
                        log.separator(&format!("{label} not started: lock_unavailable"));
                        let failure = StepFailure {
                            reason: "lock_unavailable",
                            error: None,
                        };
                        self.record_failure(index, attempt, &failure, None)?;
                        return Ok(Attempted::Failed(failure));
                    }
                }
            }
        };
        let round = self
            .file()
            .cursor
            .review_round
            .unwrap_or(1)
            .clamp(1, review.max_rounds.max(1));
        let started = timestamp(self.engine.clock.now());
        let name = step.name.clone();
        let step_lock = lease.clone();
        let recorded = self.update(|file| {
            file.cursor.attempt = attempt;
            file.cursor.review_round = Some(round);
            file.cursor.pgid = None;
            let record = record_mut(file, index, &name);
            record.status = StepStatus::Pending;
            record.attempts = attempt;
            record.started.get_or_insert(started);
            record.reason = None;
            record.exit = None;
            record.error = None;
            record.ended = None;
            if let Some((lock, lease_id)) = step_lock {
                file.locks.push(LockRecord {
                    name: lock,
                    scope: LockScope::Step,
                    lease_id,
                    state: LockState::Active,
                });
            }
        });
        let result = match recorded {
            Ok(()) => {
                self.resumed = None;
                self.rounds(index, step, review, attempt, &session, &log, &label, round)
            }
            Err(e) => Err(e),
        };
        if let Some((name, lease_id)) = &lease {
            if self.engine.locks.lost(name) {
                self.lost = Some(name.clone());
            }
            let _ = self.engine.locks.release(name, lease_id.as_deref());
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn rounds(
        &mut self,
        index: u8,
        step: &Step,
        review: &ReviewLoop,
        attempt: u32,
        session: &SessionId,
        log: &RunLog,
        label: &str,
        mut round: u8,
    ) -> Result<Attempted> {
        let scope = review.scope.as_str();
        let mut first = true;
        loop {
            let paths = match self.review_dir(round, scope) {
                Ok(paths) => paths,
                Err(_) => {
                    self.fail(
                        Reason::EngineError,
                        Some(index),
                        "cannot prepare the review directory".into(),
                        |_| {},
                    )?;
                    return Ok(Attempted::Settled);
                }
            };
            let pending_fix = read_review(&paths, self.run_id(), round, scope).filter(|(v, _)| {
                v.status == ReviewVerdictStatus::ChangesRequested && round < review.max_rounds
            });
            let verdict = match pending_fix {
                Some((verdict, _)) => verdict,
                None => {
                    // The run_step loop already checked before the first review.
                    if !first && self.stop_before_attempt(index, step)? {
                        return Ok(Attempted::Settled);
                    }
                    let label = format!("{label} round {round} review");
                    let decided = match self.review(
                        index, step, review, attempt, session, log, &label, round, &paths,
                    )? {
                        Ok(decided) => decided,
                        Err(over) => return Ok(over),
                    };
                    match decided {
                        Decided::Fix(verdict) => verdict,
                        Decided::Approved(text) => {
                            let reason = self.after_human.then_some("rerun_after_human");
                            self.complete_step(index, step, reason, None, Vec::new(), Some(text))?;
                            return Ok(Attempted::Settled);
                        }
                        Decided::Blocked(text) => {
                            self.review_blocked(index, step, round, scope, &paths, text)?;
                            return Ok(Attempted::Settled);
                        }
                        Decided::Exhausted => {
                            self.review_exhausted(index, step, review, round)?;
                            return Ok(Attempted::Settled);
                        }
                    }
                }
            };
            first = false;
            // §4.8: the cutoff is checked before each fix as well.
            if self.stop_before_attempt(index, step)? {
                return Ok(Attempted::Settled);
            }
            let value = self.review_value(round, scope, &paths, Some(&verdict));
            let label = format!("{label} round {round} fix");
            if let Ran::Over(over) =
                self.inner(index, step, &review.fix, attempt, log, &label, value)?
            {
                return Ok(over);
            }
            round += 1;
            self.update(|file| file.cursor.review_round = Some(round))?;
        }
    }

    fn review_dir(&self, round: u8, scope: &str) -> Result<ReviewPaths> {
        let layout = &self.context.layout;
        directory(&layout.reviews())?;
        let paths = layout.review(round, scope)?;
        directory(paths.dir())?;
        Ok(paths)
    }

    /// The `review` variable (§4.4), as JSON text.
    fn review_value(
        &self,
        round: u8,
        scope: &str,
        paths: &ReviewPaths,
        verdict: Option<&ReviewVerdict>,
    ) -> String {
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        json!({
            "round": round,
            "scope": scope,
            "dir": path(paths.dir()),
            "request": path(&paths.request()),
            "findings": path(&paths.findings()),
            "verdict_path": path(&paths.verdict()),
            "status": verdict.map_or("pending", |v| status_name(v.status)),
            "blocking": verdict.map_or(0, |v| v.blocking),
        })
        .to_string()
    }

    /// Steps 1–3 of a round: `request.json`, the `review` command, its
    /// verdict. `Err` carries an attempt that is already over.
    #[allow(clippy::too_many_arguments)]
    fn review(
        &mut self,
        index: u8,
        step: &Step,
        review: &ReviewLoop,
        attempt: u32,
        session: &SessionId,
        log: &RunLog,
        label: &str,
        round: u8,
        paths: &ReviewPaths,
    ) -> Result<std::result::Result<Decided, Attempted>> {
        let scope = review.scope.as_str();
        let request = self.review_request(session, round, scope);
        let written = remove(&paths.verdict())
            .and_then(|()| remove(&paths.findings()))
            .map_err(strata_handoff::io_error)
            .and(request)
            .and_then(|request| self.context.layout.write_review_request(&request));
        if let Err(e) = written {
            log.separator(&format!("{label} not started: setup_failed"));
            let failure = StepFailure {
                reason: "setup_failed",
                error: Some(StepError::of_error(&e)),
            };
            self.record_failure(index, attempt, &failure, None)?;
            return Ok(Err(Attempted::Failed(failure)));
        }
        self.manifest_review(round, scope, ReviewStatus::Pending);
        let value = self.review_value(round, scope, paths, None);
        if let Ran::Over(over) =
            self.inner(index, step, &review.review, attempt, log, label, value)?
        {
            return Ok(Err(over));
        }
        let Some((verdict, text)) = read_review(paths, self.run_id(), round, scope) else {
            log.separator(&format!(
                "{label}: no valid {VERDICT} in reviews/{}",
                paths_name(round, scope)
            ));
            let failure = StepFailure {
                reason: "verdict_missing",
                error: None,
            };
            self.record_failure(index, attempt, &failure, None)?;
            return Ok(Err(Attempted::Failed(failure)));
        };
        let status = match verdict.status {
            ReviewVerdictStatus::Approved => ReviewStatus::Approved,
            ReviewVerdictStatus::ChangesRequested => ReviewStatus::ChangesRequested,
            ReviewVerdictStatus::Blocked => ReviewStatus::Blocked,
        };
        self.manifest_review(round, scope, status);
        Ok(Ok(match verdict.status {
            ReviewVerdictStatus::Approved => Decided::Approved(text),
            ReviewVerdictStatus::Blocked => Decided::Blocked(text),
            ReviewVerdictStatus::ChangesRequested if round < review.max_rounds => {
                Decided::Fix(verdict)
            }
            ReviewVerdictStatus::ChangesRequested => Decided::Exhausted,
        }))
    }

    fn review_request(
        &mut self,
        session: &SessionId,
        round: u8,
        scope: &str,
    ) -> Result<ReviewRequest> {
        let mut repos = BTreeMap::new();
        for repo in self.flow.named_repos() {
            let paths = self.engine.host.repo_paths(&repo)?;
            repos.insert(
                repo,
                Workspace {
                    workspace: paths.workspace,
                },
            );
        }
        let previous = match round.checked_sub(1).filter(|&r| r >= 1) {
            Some(prev) => {
                let dir = review_dir_name(prev, scope)?;
                Some(PreviousReview {
                    verdict: format!("reviews/{dir}/{VERDICT}"),
                    findings: format!("reviews/{dir}/{FINDINGS}"),
                })
            }
            None => None,
        };
        Ok(ReviewRequest {
            schema_version: HANDOFF_SCHEMA,
            version: None,
            run_id: self.run_id().clone(),
            round,
            scope: scope.to_owned(),
            created: timestamp(self.engine.clock.now()),
            target: ReviewTarget {
                session: session.clone(),
                repos,
                diff_hint: format!("git-strata diff --session {session}"),
            },
            criteria: None,
            previous,
            expects: ReviewExpects {
                findings: FINDINGS.into(),
                verdict: VERDICT.into(),
            },
        })
    }

    /// The manifest's entry for the round. Best effort: the manifest is the
    /// caller's file, and the loop does not depend on it.
    fn manifest_review(&self, round: u8, scope: &str, status: ReviewStatus) {
        let Ok(dir) = review_dir_name(round, scope) else {
            return;
        };
        let now = timestamp(self.engine.clock.now());
        let _ = self.context.layout.update_manifest(|m| {
            match m.reviews.iter_mut().find(|r| r.dir == dir) {
                Some(entry) => {
                    entry.status = status;
                    entry.updated = now;
                }
                None => m.reviews.push(ReviewEntry {
                    verdict: format!("reviews/{dir}/{VERDICT}"),
                    dir: dir.clone(),
                    round,
                    scope: scope.to_owned(),
                    status,
                    updated: now,
                }),
            }
            m.updated = now;
            Ok(())
        });
    }

    /// One `review` or `fix` command, appended to the step's `run.log`.
    #[allow(clippy::too_many_arguments)]
    fn inner(
        &mut self,
        index: u8,
        step: &Step,
        command: &ReviewCommand,
        attempt: u32,
        log: &RunLog,
        label: &str,
        review: String,
    ) -> Result<Ran> {
        let inner = inner_step(step, command);
        let prepared = self
            .context
            .layout
            .step(index, &step.name)
            .and_then(|paths| {
                let mut vars = self.step_vars(index, &inner)?;
                vars.insert("review".into(), review);
                self.prepare(index, &inner, &paths, vars)
            });
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                log.separator(&format!("{label} not started: setup_failed"));
                let failure = StepFailure {
                    reason: "setup_failed",
                    error: Some(StepError::of_error(&e)),
                };
                self.record_failure(index, attempt, &failure, None)?;
                return Ok(Ran::Over(Attempted::Failed(failure)));
            }
        };
        self.update(|file| {
            file.cursor.phase = Phase::Running;
            file.cursor.pgid = None;
        })?;
        let clock = self.engine.clock;
        let interrupt = self.interrupt();
        let limits = self.engine.limits;
        let store = &mut self.store;
        let mut pgid_error = None;
        let outcome = exec::run_with(
            &prepared.spec,
            label,
            log,
            interrupt,
            |pgid| {
                if let Err(e) = store.update(clock, |file| file.cursor.pgid = Some(pgid)) {
                    pgid_error = Some(e);
                }
            },
            &limits,
        );
        if let Some(e) = pgid_error {
            return Err(e);
        }
        let exit = exit_code(&outcome);
        let envelope = parse_envelope(&outcome.stdout_tail);
        let gate_rerun = self.gate_rerun.take();
        match judge(
            &outcome,
            envelope.as_ref(),
            prepared.envelope_required,
            self.after_human,
        ) {
            Judged::Interrupted => {
                let unknown = outcome.pgid.is_some();
                self.park(Reason::Interrupted, Some(index), |file| {
                    file.cursor.phase = if unknown {
                        Phase::Running
                    } else {
                        Phase::Pending
                    };
                    let record = record_mut(file, index, &step.name);
                    record.exit = exit;
                    record.reason = Some("interrupted".into());
                })?;
                Ok(Ran::Over(Attempted::Settled))
            }
            Judged::Human(gate) => {
                let quiet = gate_rerun == Some(gate.reason);
                self.human_gate(index, &prepared, &gate, quiet, exit)?;
                Ok(Ran::Over(Attempted::Settled))
            }
            // No automatic rerun inside a loop: a human decides.
            Judged::PlanChanged => {
                let gate = HumanGate {
                    reason: Reason::NotConfirmed,
                    gate: envelope
                        .as_ref()
                        .and_then(|e| e.error.as_ref())
                        .and_then(|e| e.command.clone()),
                    sub_reason: Some("plan_changed".into()),
                };
                self.human_gate(index, &prepared, &gate, false, exit)?;
                Ok(Ran::Over(Attempted::Settled))
            }
            Judged::Corrupt(error) => {
                let summary = format!(
                    "step {} reported corrupt state ({})",
                    dir_label(index, &step.name),
                    error.code
                );
                self.fail(Reason::CorruptState, Some(index), summary, |file| {
                    file.cursor.phase = Phase::Pending;
                    file.cursor.pgid = None;
                    let record = record_mut(file, index, &step.name);
                    record.status = StepStatus::Failed;
                    record.exit = exit;
                    record.error = Some(error);
                    record.reason = Some("corrupt".into());
                })?;
                Ok(Ran::Over(Attempted::Settled))
            }
            Judged::Failed { reason, error } => {
                let failure = StepFailure { reason, error };
                self.record_failure(index, attempt, &failure, exit)?;
                Ok(Ran::Over(Attempted::Failed(failure)))
            }
            Judged::Exited { .. } => {
                // The outcome is known: a stop from here on is safe to resume.
                self.update(|file| {
                    file.cursor.phase = Phase::Pending;
                    file.cursor.pgid = None;
                    record_mut(file, index, &step.name).exit = exit;
                })?;
                Ok(Ran::Done)
            }
        }
    }

    /// `blocked`: wait for a human, with the verdict in the event (§4.8).
    fn review_blocked(
        &mut self,
        index: u8,
        step: &Step,
        round: u8,
        scope: &str,
        paths: &ReviewPaths,
        text: String,
    ) -> Result<()> {
        let dir = paths_name(round, scope);
        let summary = format!(
            "step {}: review {dir} reported blocked; read reviews/{dir}/{FINDINGS}",
            dir_label(index, &step.name)
        );
        let mut info = self.stop_info(
            Some(index),
            summary,
            ActionRequired {
                resume: Some(self.resume_command()),
                ..ActionRequired::default()
            },
        );
        info.verdict = Some(paths.verdict());
        info.also = Some(EVENT_REVIEW_BLOCKED.into());
        let wait = Wait {
            reason: Reason::ReviewBlocked,
            gate: None,
            commands: Vec::new(),
            proposals: Vec::new(),
            since: timestamp(self.engine.clock.now()),
        };
        self.stop(
            RunState::WaitingHuman,
            Some(Reason::ReviewBlocked),
            false,
            info,
            Some(wait),
            |file| {
                file.verdict = Some(text);
                file.cursor.phase = Phase::Gate;
                file.cursor.pgid = None;
                let record = record_mut(file, index, &step.name);
                record.status = StepStatus::Blocked;
                record.reason = Some(Reason::ReviewBlocked.as_str().into());
            },
        )
    }

    /// `changes_requested` in the last round: `on_exhausted`.
    fn review_exhausted(
        &mut self,
        index: u8,
        step: &Step,
        review: &ReviewLoop,
        round: u8,
    ) -> Result<()> {
        let dir = paths_name(round, &review.scope);
        let summary = format!(
            "step {}: review rounds exhausted after {round}; read reviews/{dir}/{FINDINGS}",
            dir_label(index, &step.name)
        );
        let exhausted = |file: &mut crate::run::RunFile| {
            let record = record_mut(file, index, &step.name);
            record.status = StepStatus::Failed;
            record.reason = Some(Reason::ReviewRoundsExhausted.as_str().into());
        };
        let paths = self.context.layout.review(round, &review.scope)?;
        let (to, reason, action) = match review.on_exhausted {
            FailureAction::Park => (
                RunState::Parked,
                Reason::ReviewRoundsExhausted,
                Some(self.resume_action()),
            ),
            FailureAction::Abort => (RunState::Failed, Reason::StepFailed, None),
        };
        let mut info = self.stop_info(Some(index), summary, action.clone().unwrap_or_default());
        info.action = action;
        info.verdict = Some(paths.verdict());
        info.also = Some(EVENT_REVIEW_BLOCKED.into());
        self.stop(to, Some(reason), false, info, None, exhausted)
    }
}

fn paths_name(round: u8, scope: &str) -> String {
    review_dir_name(round, scope).unwrap_or_else(|_| format!("r{round}-{scope}"))
}
