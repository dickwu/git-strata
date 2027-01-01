//! One run, driven through the state machine (§1.4): steps in order, the
//! error policy (§4.7), cutoffs (§4.10), human gates (§4.11) and resume
//! (§4.12). Every change reaches `run.json` before anything acts on it, and
//! every event is sent only after its transition is on disk.
//!
//! The caller supplies what this crate must not decide or reach itself: the
//! frozen, validated [`Flow`]; the run directory under its handoff root and
//! the built-in values that need configuration or a session ([`Context`]);
//! repo paths and the inherited environment ([`Host`]); the daemon's named
//! locks ([`Locks`]); `webhook_emit` ([`Notifier`]); the clock; and the
//! interrupt flag its signal handlers set. [`NoLocks`] and [`NoNotifier`]
//! are the no-op versions.
//!
//! `review_loop` steps (§4.8) and `gate: "deps"` steps (§4.11) live in the
//! `review` and `gate` submodules; the caller supplies the dependency proposals a gate
//! reads ([`Host::proposals`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_handoff::layout::{OUTPUT, StepPaths, VERDICT, step_dir_name};
use strata_handoff::{
    CandidateVersion, HandoffFile, Input, InputKind, Layout, SCHEMA_VERSION as HANDOFF_SCHEMA,
    StepExpects, StepInput, StepStatus, StepVerdict, StepVerdictStatus, io_error,
};
use strata_types::{
    BlobId, Code, PlanId, RepoName, RepoPath, RunId, SessionId, StrataError, serde_rfc3339,
};

use crate::cutoff::{Clock, Cutoff, CutoffCheck, check_cutoff, step_cutoff};
use crate::envelope::{HumanGate, Judged, StepError, judge, step_envelope};
use crate::exec::{self, After, Interrupt, Limits, Outcome, Program, RunLog, Spec};
use crate::run::{
    ActionRequired, Cursor, LockRecord, LockScope, LockState, Notifier, Phase, Queue, RunFile,
    RunLock, RunStore, StepRecord, TransitionInfo, Wait, directory, is_cancel_requested,
    new_run_file_in_state, rename_exclusive, timestamp,
};
use crate::template::{render_env, shell_quote, single_quote};
use crate::{
    ErrorPolicy, FailureAction, Flow, Gate, Reason, Result, RunState, Step, StrictPublish, When,
    render_raw, render_shell, scan_template,
};

mod cancel;
mod gate;
mod prewait;
mod queue;
mod review;
mod strict;

pub use cancel::{cancel_offline, step_still_running};
pub use strict::{Plan, PlanState};

/// Private inputs to a separate delivery check. I return no commands,
/// variables, verdict text, workspace paths or handles into the handoff.
pub struct CompletedStrict {
    pub session: SessionId,
    pub evidence: crate::run::Evidence,
    pub paths: BTreeMap<RepoName, Vec<RepoPath>>,
    pub completed_at: SystemTime,
}

/// Inspect one strict run without driving the runner or consulting a host.
/// A live or locked run returns Busy. A failed, canceled or superseded
/// candidate returns None. Missing or inconsistent proof is an error.
/// Success establishes the final round only. The caller still has to verify
/// these selectors and trees against the stored plan and its delivery.
pub fn completed_strict(
    root: &Path,
    run: &RunId,
    session: &SessionId,
    plan: &PlanId,
) -> Result<Option<CompletedStrict>> {
    let layout = Layout::new(root, run.clone());
    layout.with_flow_snapshot(
        |file: &RunFile| file.completed_slot(run, session, plan),
        |snapshot| strict::completed(&layout, snapshot),
    )
}

/// How often a busy named lock is asked for again (§4.9).
pub const LOCK_RETRY: Duration = Duration::from_secs(5);
/// Retry delays double up to this, unless the configured delay is longer.
pub const RETRY_DELAY_CAP: Duration = Duration::from_secs(300);
const PAUSE_SLICE: Duration = Duration::from_millis(100);

/// A step repo's paths, resolved again for every attempt: a session sync can
/// move the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoPaths {
    /// The repo's workspace in the run's session.
    pub workspace: PathBuf,
    /// The repo's main checkout.
    pub main: PathBuf,
}

/// What the engine needs from the machine around it.
pub trait Host {
    /// `$NAME` in `env` values (§4.3): the environment the runner inherited.
    fn env_var(&self, name: &str) -> Option<String>;
    /// `repo_dir`, `repo_main`, and the default `cwd` of a step with `repo`.
    fn repo_paths(&mut self, repo: &RepoName) -> Result<RepoPaths>;
    /// `origin_head`, asked for only by a step that refers to it.
    fn origin_head(&mut self) -> Result<String>;
    /// `gate: "deps"`: the open dependency proposals on these repos
    /// (`Pending`, and `AwaitingPublish` while its session lives), from the
    /// read-only `deps_list` or, without a daemon, the read-only store; and
    /// the run session's replaced (`Superseded`) ones, which are in a
    /// session gate's scope and judged by their replacement.
    fn proposals(&mut self, repos: &[RepoName]) -> Result<Vec<Proposal>>;
    /// One proposal in any state, to follow a replacement; `None` if there
    /// is no such proposal.
    fn proposal(&mut self, id: u64) -> Result<Option<Proposal>>;

    /// Capture the source session once per strict round.
    fn prepare_plan(&mut self, session: &SessionId, request: &StrictPublish) -> Result<Plan>;
    /// Fetch the pinned trees and verify the selectors, source and plan status.
    fn fetch_plan(
        &mut self,
        id: &PlanId,
        session: &SessionId,
        request: &StrictPublish,
    ) -> Result<Plan>;
    /// Export the exact git trees into a new private root and fingerprint them.
    fn materialize(&mut self, plan: &Plan, root: &Path) -> Result<BlobId>;
    /// Re-read the isolated inputs without trusting any state saved by a child.
    fn verify_candidate(&mut self, root: &Path, version: &CandidateVersion) -> Result<()>;
    /// Run the original plan through the normal confirmation and claim gates.
    fn execute_plan(&mut self, id: &PlanId, after_human: bool) -> Result<()>;
}

/// A dependency proposal, as much of it as `gate: "deps"` needs (§4.11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub id: u64,
    pub repo: RepoName,
    /// The session the proposal came from; `None` for one from main.
    pub session: Option<SessionId>,
    pub state: ProposalState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalState {
    AwaitingPublish,
    Pending,
    Applied,
    Superseded { by: u64 },
}

/// One `acquire` (§4.9).
#[derive(Clone, Copy, Debug)]
pub struct LockRequest<'a> {
    pub name: &'a str,
    pub scope: LockScope,
    pub run_id: &'a RunId,
    pub flow: &'a str,
    pub step: Option<&'a str>,
}

/// Queue position and promotion status returned by `Locks::enqueue`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueStatus {
    pub position: usize,
    pub promoted: bool,
    pub can_claim: bool,
    pub ready_in_ms: Option<u64>,
    /// The run that lost the lock last, if its lease expired without a
    /// release: a step of it may still be running.
    pub lapsed_run: Option<RunId>,
}

/// The daemon's named locks, supplied by the caller. The engine retries a
/// `Busy` acquire every [`LOCK_RETRY`] until the wait runs out; it ignores
/// errors from `suspend` and `release`, because an unrenewed lease expires
/// by itself. Only [`cancel_offline`] needs its `release`: it frees a
/// suspended lease, which can have hours left.
pub trait Locks {
    /// The lease ID, or `None` where no lock service applies.
    fn acquire(&mut self, request: &LockRequest<'_>) -> Result<Option<String>>;
    fn suspend(&mut self, name: &str, lease_id: Option<&str>, hold_secs: u64) -> Result<()>;
    fn release(&mut self, name: &str, lease_id: Option<&str>) -> Result<()>;
    /// Enqueue or heartbeat a waiter in the daemon's FIFO queue (`flow.queue`).
    fn enqueue(&mut self, _request: &LockRequest<'_>, _queue: Queue) -> Result<QueueStatus> {
        Ok(QueueStatus {
            position: 1,
            promoted: true,
            can_claim: true,
            ready_in_ms: Some(0),
            lapsed_run: None,
        })
    }
    /// Remove a waiter from the daemon's FIFO queue (`flow.queue`).
    fn dequeue(&mut self, _name: &str, _run_id: &RunId) -> Result<()> {
        Ok(())
    }
    /// Whether the heartbeat found this lease lost (`flow_lock_lost`).
    fn lost(&self, _name: &str) -> bool {
        false
    }
}

/// Grants every lock: for a caller without a lock service.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoLocks;

impl Locks for NoLocks {
    fn acquire(&mut self, _: &LockRequest<'_>) -> Result<Option<String>> {
        Ok(None)
    }

    fn suspend(&mut self, _: &str, _: Option<&str>, _: u64) -> Result<()> {
        Ok(())
    }

    fn release(&mut self, _: &str, _: Option<&str>) -> Result<()> {
        Ok(())
    }
}

/// The run directory and the built-in values that come from outside the
/// flow (§4.4). Supplied again on resume; none of it is persisted.
#[derive(Clone, Debug)]
pub struct Context {
    /// `<root>/handoff/<run_id>`, already created by the caller.
    pub layout: Layout,
    /// `session_dir`; `None` without a session.
    pub session_dir: Option<PathBuf>,
    /// `branch`: the flow's main repo's publish branch.
    pub branch: Option<String>,
    /// `home`.
    pub home: PathBuf,
    /// `strata_bin`, and the program a `"command": "git-strata"` step runs.
    pub strata_bin: PathBuf,
}

/// The caller's side of a run.
pub struct Engine<'a> {
    clock: &'a dyn Clock,
    notifier: &'a mut dyn Notifier,
    locks: &'a mut dyn Locks,
    host: &'a mut dyn Host,
    interrupt: &'a AtomicBool,
    limits: Limits,
}

impl fmt::Debug for Engine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("interrupt", &self.interrupt)
            .finish_non_exhaustive()
    }
}

impl<'a> Engine<'a> {
    /// `interrupt` is set by the caller's SIGINT/SIGTERM handler. A step
    /// that is running is then terminated and the run parked.
    pub fn new(
        clock: &'a dyn Clock,
        notifier: &'a mut dyn Notifier,
        locks: &'a mut dyn Locks,
        host: &'a mut dyn Host,
        interrupt: &'a AtomicBool,
    ) -> Self {
        Self {
            clock,
            notifier,
            locks,
            host,
            interrupt,
            limits: Limits::DESIGN,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
}

/// `flow run`: the parts of a new run that are not in the flow.
#[derive(Clone, Debug, Default)]
pub struct NewRun {
    /// `--skip`.
    pub skip: BTreeSet<String>,
    pub session: Option<SessionId>,
    pub ticket: Option<String>,
    /// Wait in the daemon's FIFO queue if the flow lock is busy (`--queue`).
    pub queue: bool,
    /// Post-release settle delay in seconds when queued (`--settle-secs`).
    pub settle_secs: u32,
    /// `--wait-pid <pid>`, with its start time captured at `flow run`.
    pub wait_pid: Option<crate::run::WaitPid>,
}

impl NewRun {
    /// The initial `run.json` pre-wait record, if this run has one.
    fn prewait(&self, flow: &Flow) -> Option<crate::run::Prewait> {
        let wait_until = flow.wait_until.is_some();
        if self.wait_pid.is_none() && !wait_until {
            return None;
        }
        Some(crate::run::Prewait {
            wait_pid: self.wait_pid.clone(),
            wait_until,
            phase: crate::run::PrewaitPhase::Pending,
            detail: Some("pre-wait has not started".into()),
            since: None,
            probes: 0,
            last_exit: None,
        })
    }

    /// The initial `run.json` queue record, if this run waits in the queue.
    fn queue(&self, flow: &Flow, now: SystemTime) -> Option<Queue> {
        (self.queue && flow.lock.is_some()).then(|| Queue::new(self.settle_secs, now))
    }
}

/// `flow resume`'s choices. At most one of the three.
#[derive(Clone, Debug, Default)]
pub struct Resume {
    /// `--rerun <step>`: the step the run stopped at.
    pub rerun: Option<String>,
    /// `--skip <step>`: the step the run stopped at.
    pub skip: Option<String>,
    /// `--abort`.
    pub abort: bool,
}

/// Start a new run and drive it until it stops. Takes `flow/run.lock`,
/// writes `run.json`, then takes the flow lock. Returns the final state;
/// an error means `run.json` could not be written (or the run could not
/// start) and is left as it is on disk.
pub fn start(
    engine: &mut Engine<'_>,
    context: &Context,
    flow: &Flow,
    new: NewRun,
) -> Result<RunFile> {
    check_step_count(flow)?;
    let lock = RunLock::acquire(&context.layout)?;
    let now = engine.clock.now();
    let today = engine.clock.local(now)?.date();
    let queue = new.queue(flow, now);
    let initial_state = if queue.is_some() {
        RunState::Queued
    } else {
        RunState::Running
    };
    let mut file = new_run_file_in_state(
        context.layout.run_id().clone(),
        flow.name.clone(),
        now,
        today,
        flow.steps[0].name.clone(),
        initial_state,
    );
    file.prewait = new.prewait(flow);
    file.queue = queue;
    file.session = new.session;
    file.ticket = new.ticket;
    file.skip = new.skip;
    file.vars = flow.vars.clone();
    strict::initialize(flow, &mut file)?;
    let store = RunStore::create(&context.layout, &lock, file)?;
    let mut runner = Runner::new(engine, context, flow, store, lock);
    if runner.take_flow_lock()? && runner.prewait()? {
        runner.drive()?;
    }
    Ok(runner.store.file().clone())
}

/// Write an initial `run.json` in `RunState::Queued` before spawning a detached
/// runner child. Releases `run.lock` on return so the child can take it. With
/// `--queue`, the run has been waiting since now, not since the child's start.
pub fn prepare_detached(
    clock: &dyn Clock,
    layout: &Layout,
    flow: &Flow,
    new: NewRun,
) -> Result<RunFile> {
    check_step_count(flow)?;
    let lock = RunLock::hold(layout)?;
    let now = clock.now();
    let today = clock.local(now)?.date();
    let mut file = new_run_file_in_state(
        layout.run_id().clone(),
        flow.name.clone(),
        now,
        today,
        flow.steps[0].name.clone(),
        RunState::Queued,
    );
    file.prewait = new.prewait(flow);
    file.queue = new.queue(flow, now);
    file.session = new.session;
    file.ticket = new.ticket;
    file.skip = new.skip;
    file.vars = flow.vars.clone();
    strict::initialize(flow, &mut file)?;
    let store = RunStore::create(layout, &lock, file)?;
    Ok(store.file().clone())
}

/// Entrypoint for the detached `git-strata flow _run` child: acquires
/// `run.lock`, opens the `queued` `run.json`, takes the flow lock (from the
/// FIFO queue if `run.json` says so), transitions to `running`, and drives
/// the flow.
pub fn run_detached(engine: &mut Engine<'_>, context: &Context, flow: &Flow) -> Result<RunFile> {
    check_step_count(flow)?;
    let lock = RunLock::patiently(|| RunLock::acquire(&context.layout))?;
    let store = RunStore::open(&context.layout, &lock)?;
    if store.file().state.is_terminal() {
        return Ok(store.file().clone());
    }
    strict::check_progress(flow, store.file())?;
    let mut runner = Runner::new(engine, context, flow, store, lock);
    if is_cancel_requested(&context.layout) {
        runner.cancel(None, |_| {})?;
        return Ok(runner.store.file().clone());
    }
    if runner.take_flow_lock()? && runner.prewait()? {
        runner.drive()?;
    }
    Ok(runner.store.file().clone())
}

/// Resume a stopped or stale run (§4.12) and drive it until it stops.
/// `flow` must be the run's frozen `resolved.json`.
pub fn resume(
    engine: &mut Engine<'_>,
    context: &Context,
    flow: &Flow,
    options: Resume,
) -> Result<RunFile> {
    let choices = usize::from(options.abort)
        + usize::from(options.rerun.is_some())
        + usize::from(options.skip.is_some());
    if choices > 1 {
        return Err(resume_error(
            "flow_resume_choice",
            "choose at most one of --rerun, --skip and --abort",
        ));
    }
    check_step_count(flow)?;
    let lock = RunLock::acquire(&context.layout)?;
    let store = RunStore::open(&context.layout, &lock)?;
    let file = store.file();
    if file.state.is_terminal() {
        return Err(
            StrataError::new(Code::InvalidInput, "the flow run has already finished").with_detail(
                json!({"reason": "flow_finished", "run_id": file.run_id, "state": file.state}),
            ),
        );
    }
    if file.flow != flow.name {
        return Err(resume_error(
            "flow_mismatch",
            "the flow name does not match the run",
        ));
    }
    let matches = |index: u8, name: &str| {
        usize::from(index)
            .checked_sub(1)
            .and_then(|i| flow.steps.get(i))
            .is_some_and(|step| step.name == name)
    };
    if !matches(file.cursor.step, &file.cursor.name)
        || file
            .steps
            .iter()
            .any(|record| !matches(record.index, &record.name))
    {
        return Err(crate::run::corrupt(
            "flow state does not match the frozen flow",
        ));
    }
    if let Some(name) = options.rerun.as_ref().or(options.skip.as_ref())
        && *name != file.cursor.name
    {
        return Err(StrataError::new(
            Code::InvalidInput,
            "only the step the run stopped at can be named",
        )
        .with_detail(json!({"reason": "flow_resume_step", "step": file.cursor.name})));
    }
    if !options.abort {
        strict::check_progress(flow, file)?;
        if options.skip.is_some() && strict::protected(flow, file.cursor.step) {
            return Err(StrataError::new(
                Code::InvalidInput,
                "a required strict step cannot be skipped",
            )
            .with_detail(json!({"reason":"flow_resume_step", "step": file.cursor.name})));
        }
    }
    let mut runner = Runner::new(engine, context, flow, store, lock);
    runner.flush()?;
    runner.resume(&options)?;
    Ok(runner.store.file().clone())
}

/// The delay before retry `retry` (0-based): the configured delay, doubled
/// each time up to [`RETRY_DELAY_CAP`], never shorter than configured.
pub fn retry_delay(base_secs: u64, retry: u32) -> Duration {
    let factor = 1u64.checked_shl(retry).unwrap_or(u64::MAX);
    let doubled = base_secs.saturating_mul(factor);
    Duration::from_secs(doubled.min(RETRY_DELAY_CAP.as_secs()).max(base_secs))
}

fn check_step_count(flow: &Flow) -> Result<()> {
    if flow.steps.is_empty() || flow.steps.len() > 99 {
        return Err(
            StrataError::new(Code::InvalidInput, "a flow has 1 to 99 steps")
                .with_detail(json!({"reason": "flow_invalid", "rule": "F1"})),
        );
    }
    Ok(())
}

fn resume_error(reason: &str, message: &str) -> StrataError {
    StrataError::new(Code::InvalidInput, message).with_detail(json!({"reason": reason}))
}

/// Why one attempt counts as failed, for the error policy.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StepFailure {
    reason: &'static str,
    error: Option<StepError>,
}

enum Attempted {
    /// The run stopped, the step finished or a strict round restarted.
    Settled,
    /// Run the next attempt at once (`plan_changed`).
    Again,
    Failed(StepFailure),
}

enum Acquired {
    Lease(Option<String>),
    /// Refused, and there is no time left to ask again.
    Unavailable(StrataError),
    Interrupted,
}

/// A step's command, ready to start.
struct Prepared {
    vars: BTreeMap<String, String>,
    spec: Spec,
    /// For a human: the full rendered command line.
    display: String,
    envelope_required: bool,
    workspace: Option<PathBuf>,
}

struct Runner<'r, 'a> {
    engine: &'r mut Engine<'a>,
    context: &'r Context,
    flow: &'r Flow,
    store: RunStore,
    lock: RunLock,
    /// The reason the resumed run had stopped for, until an attempt starts.
    /// The same stop again is not announced a second time (§4.10).
    resumed: Option<Reason>,
    /// On the rerun after a human gate (§4.11): the gate it stopped at.
    gate_rerun: Option<Reason>,
    /// The step stopped at a human gate before this resume. Only ordinary
    /// commands may treat a subsequent `NoCommit` as completion.
    after_human: bool,
    /// The automatic rerun after `plan_changed` was used.
    plan_rerun: bool,
    /// A step lock was found lost during the last attempt.
    lost: Option<String>,
}

impl<'r, 'a> Runner<'r, 'a> {
    fn new(
        engine: &'r mut Engine<'a>,
        context: &'r Context,
        flow: &'r Flow,
        store: RunStore,
        lock: RunLock,
    ) -> Self {
        Self {
            engine,
            context,
            flow,
            store,
            lock,
            resumed: None,
            gate_rerun: None,
            after_human: false,
            plan_rerun: false,
            lost: None,
        }
    }

    fn file(&self) -> &RunFile {
        self.store.file()
    }

    fn run_id(&self) -> &RunId {
        &self.store.file().run_id
    }

    fn interrupted(&self) -> bool {
        self.engine.interrupt.load(Ordering::SeqCst) || is_cancel_requested(&self.context.layout)
    }

    /// What ends a command of this run early.
    fn interrupt(&self) -> Interrupt<'a> {
        Interrupt::of_run(self.engine.interrupt, self.context.layout.cancel_marker())
    }

    fn update<T>(&mut self, change: impl FnOnce(&mut RunFile) -> T) -> Result<T> {
        self.store.update(self.engine.clock, change)
    }

    fn flush(&mut self) -> Result<usize> {
        self.store.flush(self.engine.clock, self.engine.notifier)
    }

    fn resume_command(&self) -> String {
        format!("git-strata flow resume {}", self.run_id())
    }

    fn status_command(&self) -> String {
        format!("git-strata flow status {}", self.run_id())
    }

    // ----- driving ---------------------------------------------------------

    fn drive(&mut self) -> Result<()> {
        let flow = self.flow;
        while self.file().state == RunState::Running {
            let cursor = self.file().cursor.clone();
            let index = cursor.step;
            let Some(step) = usize::from(index)
                .checked_sub(1)
                .and_then(|i| flow.steps.get(i))
                .filter(|step| step.name == cursor.name)
            else {
                return self.fail(
                    Reason::CorruptState,
                    None,
                    "the flow state does not match the frozen flow".into(),
                    |_| {},
                );
            };
            match cursor.phase {
                Phase::Done => self.advance(index)?,
                Phase::Pending => self.run_step(index, step)?,
                Phase::Gate => self.after_human(index, step)?,
                Phase::Running => {
                    return self.fail(
                        Reason::EngineError,
                        Some(index),
                        "a step was left running".into(),
                        |_| {},
                    );
                }
            }
        }
        Ok(())
    }

    fn advance(&mut self, index: u8) -> Result<()> {
        self.resumed = None;
        self.gate_rerun = None;
        self.after_human = false;
        self.plan_rerun = false;
        let Some(next) = self.flow.steps.get(usize::from(index)) else {
            return self.complete();
        };
        let name = next.name.clone();
        let protected = strict::protected(self.flow, index + 1);
        self.update(|file| {
            file.cursor = Cursor {
                step: index + 1,
                name,
                attempt: if protected {
                    strict::next_attempt(file, index + 1)
                } else {
                    1
                },
                phase: Phase::Pending,
                pgid: None,
                review_round: file.cursor.review_round.filter(|_| protected),
            };
        })
    }

    fn run_step(&mut self, index: u8, step: &Step) -> Result<()> {
        if self.file().skip.contains(&step.name) {
            return self.finish(index, StepStatus::Skipped, Some("skip_option"));
        }
        if let Some(when) = &step.when {
            let decided = self
                .step_vars(index, step)
                .and_then(|vars| When::parse(when)?.evaluate(&vars));
            match decided {
                Ok(true) => {}
                Ok(false) => return self.finish(index, StepStatus::Skipped, Some("when_false")),
                Err(e) => {
                    let failure = StepFailure {
                        reason: "when_failed",
                        error: Some(StepError::of_error(&e)),
                    };
                    let attempt = self.file().cursor.attempt;
                    self.record_failure(index, attempt, &failure, None)?;
                    return self.give_up(index, step, failure);
                }
            }
        }
        let mut failures = 0u32;
        loop {
            if self.stop_before_attempt(index, step)? {
                return Ok(());
            }
            let attempt = self.file().cursor.attempt;
            match self.attempt(index, step, attempt)? {
                Attempted::Settled => return Ok(()),
                Attempted::Again => continue,
                Attempted::Failed(failure) => {
                    failures += 1;
                    let defaults = &self.flow.defaults;
                    let policy = step.error_policy.unwrap_or(defaults.error_policy);
                    let max = step.max_retries.unwrap_or(defaults.max_retries);
                    if policy == ErrorPolicy::Retry && failures <= u32::from(max) {
                        let base = step.retry_delay_secs.unwrap_or(defaults.retry_delay_secs);
                        if !self.pause(retry_delay(base, failures - 1)) {
                            return self.park(Reason::Interrupted, Some(index), |_| {});
                        }
                        continue;
                    }
                    return self.give_up(index, step, failure);
                }
            }
        }
    }

    /// Interrupt, lost lock and cutoff, in that order; `true` once stopped.
    fn stop_before_attempt(&mut self, index: u8, step: &Step) -> Result<bool> {
        if is_cancel_requested(&self.context.layout) {
            self.cancel(Some(index), |_| {})?;
            return Ok(true);
        }
        if self.interrupted() {
            self.park(Reason::Interrupted, Some(index), |_| {})?;
            return Ok(true);
        }
        if let Some(name) = self.lost_lock() {
            self.park_lock_lost(&name, Some(index))?;
            return Ok(true);
        }
        let cutoff = match step_cutoff(self.flow, step) {
            Ok(cutoff) => cutoff,
            Err(_) => {
                self.fail(
                    Reason::EngineError,
                    Some(index),
                    "the step's cutoff is not valid".into(),
                    |_| {},
                )?;
                return Ok(true);
            }
        };
        let Some(cutoff) = cutoff else {
            return Ok(false);
        };
        let now = match self.engine.clock.local(self.engine.clock.now()) {
            Ok(now) => now,
            Err(_) => {
                self.fail(
                    Reason::EngineError,
                    Some(index),
                    "cannot read the local time".into(),
                    |_| {},
                )?;
                return Ok(true);
            }
        };
        let check = check_cutoff(cutoff, &now, self.file().day_anchor);
        let Some(reason) = check.reason() else {
            return Ok(false);
        };
        let quiet = self.resumed.is_some_and(|r| r.is_cutoff());
        let summary = cutoff_summary(check, cutoff);
        let info = self.stop_info(Some(index), summary, self.resume_action());
        self.stop(RunState::Parked, Some(reason), quiet, info, None, |_| {})?;
        Ok(true)
    }

    fn lost_lock(&mut self) -> Option<String> {
        if let Some(name) = self.lost.take() {
            return Some(name);
        }
        let name = self.flow.lock.as_ref()?;
        let held = self
            .file()
            .locks
            .iter()
            .any(|l| l.scope == LockScope::Flow && l.name == *name);
        (held && self.engine.locks.lost(name)).then(|| name.clone())
    }

    /// Sleep in short slices; `false` if interrupted.
    fn pause(&self, duration: Duration) -> bool {
        let mut left = duration;
        while !left.is_zero() {
            if self.interrupted() {
                return false;
            }
            let slice = left.min(PAUSE_SLICE);
            self.engine.clock.sleep(slice);
            left -= slice;
        }
        !self.interrupted()
    }

    // ----- one attempt -----------------------------------------------------

    fn attempt(&mut self, index: u8, step: &Step, attempt: u32) -> Result<Attempted> {
        if strict::protected(self.flow, index)
            && let Some(result) = self.strict_before(index, step, attempt)?
        {
            return Ok(result);
        }
        if let Some(review) = &step.review_loop {
            return self.review_attempt(index, step, review, attempt);
        }
        if step.gate == Some(Gate::Deps) {
            return self.deps_gate(index, step, attempt);
        }
        let paths = match self.step_files(index, step, attempt) {
            Ok(files) => files,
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
        let (paths, log) = paths;
        let label = format!("{} attempt {attempt}", step.name);
        let prepared = match self
            .step_vars(index, step)
            .and_then(|vars| self.prepare(index, step, &paths, vars))
        {
            Ok(prepared) => prepared,
            Err(e) => {
                log.separator(&format!("{label} not started: setup_failed"));
                let failure = StepFailure {
                    reason: "setup_failed",
                    error: Some(StepError::of_error(&e)),
                };
                self.record_failure(index, attempt, &failure, None)?;
                return Ok(Attempted::Failed(failure));
            }
        };
        if self.write_input(index, step, &prepared).is_err() {
            self.fail(
                Reason::EngineError,
                Some(index),
                "cannot write the step input".into(),
                |_| {},
            )?;
            return Ok(Attempted::Settled);
        }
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

        // §4.6 step 1: the cursor says `running` before the child exists.
        let started = timestamp(self.engine.clock.now());
        let name = step.name.clone();
        let step_lock = lease.clone();
        let recorded = self.update(|file| {
            file.cursor.attempt = attempt;
            file.cursor.phase = Phase::Running;
            file.cursor.pgid = None;
            let record = record_mut(file, index, &name);
            record.status = StepStatus::Pending;
            record.attempts = attempt;
            record.started.get_or_insert(started);
            record.reason = None;
            record.set_exit(None);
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
        if let Err(e) = recorded {
            if let Some((name, lease_id)) = &lease {
                let _ = self.engine.locks.release(name, lease_id.as_deref());
            }
            return Err(e);
        }
        self.resumed = None;

        let clock = self.engine.clock;
        let interrupt = self.interrupt();
        let limits = self.engine.limits;
        let store = &mut self.store;
        let mut pgid_error = None;
        let outcome = exec::run_with(
            &prepared.spec,
            &label,
            &log,
            interrupt,
            |pgid| {
                if let Err(e) = store.update(clock, |file| file.cursor.pgid = Some(pgid)) {
                    pgid_error = Some(e);
                }
            },
            &limits,
        );
        if let Some((name, lease_id)) = &lease {
            if self.engine.locks.lost(name) {
                self.lost = Some(name.clone());
            }
            let _ = self.engine.locks.release(name, lease_id.as_deref());
        }
        if let Some(e) = pgid_error {
            // run.json cannot be written: leave it saying `running`, so
            // that resume treats the outcome as unknown.
            return Err(e);
        }

        let protected = strict::protected(self.flow, index);
        let envelope = step_envelope(&outcome.stdout_tail, &prepared.spec.env, &self.file().vars);
        let judged = judge(
            &outcome,
            envelope.as_ref(),
            prepared.envelope_required,
            self.after_human && !protected,
        );
        if protected
            && let Some(result) =
                self.check_command_inputs(index, attempt, &outcome, &judged, &prepared.spec.env)?
        {
            return Ok(result);
        }
        let gate_rerun = self.gate_rerun.take();
        match judged {
            Judged::Interrupted => {
                let unknown = outcome.pgid.is_some();
                self.park(Reason::Interrupted, Some(index), |file| {
                    file.cursor.phase = if unknown {
                        Phase::Running
                    } else {
                        Phase::Pending
                    };
                    let record = record_mut(file, index, &step.name);
                    record.set_exit(outcome.exit);
                    record.reason = Some("interrupted".into());
                })?;
                Ok(Attempted::Settled)
            }
            Judged::Human(gate) => {
                let quiet = gate_rerun == Some(gate.reason);
                self.human_gate(index, &prepared, &gate, quiet, exit_code(&outcome))?;
                Ok(Attempted::Settled)
            }
            Judged::PlanChanged if !self.plan_rerun => {
                self.plan_rerun = true;
                let failure = StepFailure {
                    reason: "plan_changed",
                    error: None,
                };
                self.record_failure(index, attempt, &failure, outcome.exit)?;
                Ok(Attempted::Again)
            }
            Judged::PlanChanged => {
                let gate = HumanGate {
                    reason: Reason::NotConfirmed,
                    gate: envelope
                        .as_ref()
                        .and_then(|e| e.error.as_ref())
                        .and_then(|e| e.command.clone()),
                    sub_reason: Some("plan_changed".into()),
                };
                self.human_gate(index, &prepared, &gate, false, exit_code(&outcome))?;
                Ok(Attempted::Settled)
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
                    record.set_exit(outcome.exit);
                    record.error = Some(error);
                    record.reason = Some("corrupt".into());
                })?;
                Ok(Attempted::Settled)
            }
            Judged::Failed { reason, error } => {
                let failure = StepFailure { reason, error };
                self.record_failure(index, attempt, &failure, outcome.exit)?;
                Ok(Attempted::Failed(failure))
            }
            Judged::Exited { no_commit } => self.exited(
                index, step, attempt, &paths, &log, &prepared, &outcome, no_commit,
            ),
        }
    }

    /// Exit status 0 (or `NoCommit` after a human): the verdict, then the
    /// captures, then the step is done.
    #[allow(clippy::too_many_arguments)]
    fn exited(
        &mut self,
        index: u8,
        step: &Step,
        attempt: u32,
        paths: &StepPaths,
        log: &RunLog,
        prepared: &Prepared,
        outcome: &Outcome,
        no_commit: bool,
    ) -> Result<Attempted> {
        let exit = exit_code(outcome);
        let mut verdict_text = None;
        match read_verdict(paths, self.run_id(), index, &step.name) {
            Ok(None) => {}
            Ok(Some((verdict, text))) => match verdict.status {
                StepVerdictStatus::Ok => verdict_text = Some(text),
                StepVerdictStatus::Failed => {
                    let failure = StepFailure {
                        reason: "verdict_failed",
                        error: None,
                    };
                    self.record_failure(index, attempt, &failure, outcome.exit)?;
                    return Ok(Attempted::Failed(failure));
                }
                StepVerdictStatus::Blocked => {
                    let summary = format!(
                        "step {} reported blocked in its verdict",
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
                    let since = timestamp(self.engine.clock.now());
                    let wait = Wait {
                        reason: Reason::StepBlocked,
                        gate: None,
                        commands: Vec::new(),
                        proposals: Vec::new(),
                        since,
                    };
                    self.stop(
                        RunState::WaitingHuman,
                        Some(Reason::StepBlocked),
                        false,
                        info,
                        Some(wait),
                        |file| {
                            file.verdict = Some(text);
                            file.cursor.phase = Phase::Gate;
                            file.cursor.pgid = None;
                            let record = record_mut(file, index, &step.name);
                            record.status = StepStatus::Blocked;
                            record.exit = exit;
                            record.reason = Some("verdict_blocked".into());
                        },
                    )?;
                    return Ok(Attempted::Settled);
                }
            },
            Err(_) => {
                let failure = StepFailure {
                    reason: "verdict_invalid",
                    error: None,
                };
                self.record_failure(index, attempt, &failure, outcome.exit)?;
                return Ok(Attempted::Failed(failure));
            }
        }

        let mut captured = Vec::new();
        if let (Some(name), Some(value)) = (&step.capture, &outcome.capture) {
            captured.push((name.clone(), value.clone()));
        }
        if !step.capture_after.is_empty() {
            let mut scope = prepared.vars.clone();
            scope.extend(captured.iter().cloned());
            let clock = self.engine.clock;
            let interrupt = self.interrupt();
            let store = &mut self.store;
            let mut pgid_error = None;
            let after = exec::capture_after(
                &step.capture_after,
                &scope,
                &prepared.spec.cwd,
                &prepared.spec.env,
                log,
                interrupt,
                |pgid| {
                    if let Err(e) = store.update(clock, |file| file.cursor.pgid = Some(pgid)) {
                        pgid_error = Some(e);
                    }
                },
            );
            if let Some(e) = pgid_error {
                return Err(e);
            }
            match after {
                Ok(After::Captured(values)) => captured.extend(values),
                Ok(After::Failed { outcome, .. })
                    if outcome.failure == Some(exec::Failure::Interrupted) =>
                {
                    // The main command finished; its captures did not.
                    // Leave the step `running` for resume to decide.
                    self.park(Reason::Interrupted, Some(index), |file| {
                        file.cursor.phase = Phase::Running;
                    })?;
                    return Ok(Attempted::Settled);
                }
                Ok(After::Failed { outcome, .. }) => {
                    let failure = StepFailure {
                        reason: "capture_after_failed",
                        error: None,
                    };
                    self.record_failure(index, attempt, &failure, outcome.exit)?;
                    return Ok(Attempted::Failed(failure));
                }
                Err(e) => {
                    let failure = StepFailure {
                        reason: "render_failed",
                        error: Some(StepError::of_error(&e)),
                    };
                    self.record_failure(index, attempt, &failure, outcome.exit)?;
                    return Ok(Attempted::Failed(failure));
                }
            }
        }

        let reason = if no_commit {
            Some("no_commit")
        } else if self.after_human {
            Some("rerun_after_human")
        } else {
            None
        };
        let done = self.complete_step(index, step, reason, exit, captured, verdict_text);
        match done {
            Err(e) if e.code == Code::TooLarge => {
                self.fail(
                    Reason::EngineError,
                    Some(index),
                    "the flow state would exceed its size limit".into(),
                    |file| {
                        file.cursor.phase = Phase::Pending;
                        file.cursor.pgid = None;
                        let record = record_mut(file, index, &step.name);
                        record.status = StepStatus::Failed;
                        record.exit = exit;
                        record.reason = Some("state_too_large".into());
                    },
                )?;
            }
            other => other?,
        }
        Ok(Attempted::Settled)
    }

    fn record_failure(
        &mut self,
        index: u8,
        attempt: u32,
        failure: &StepFailure,
        exit: Option<exec::Exit>,
    ) -> Result<()> {
        let ended = timestamp(self.engine.clock.now());
        let name = self.flow.steps[usize::from(index) - 1].name.clone();
        let failure = failure.clone();
        self.update(|file| {
            // The outcome is known: the next attempt may start safely.
            file.cursor.attempt = attempt + 1;
            file.cursor.phase = Phase::Pending;
            file.cursor.pgid = None;
            file.locks.retain(|l| l.scope == LockScope::Flow);
            let record = record_mut(file, index, &name);
            record.attempts = record.attempts.max(attempt);
            record.reason = Some(failure.reason.into());
            record.error = failure.error;
            record.set_exit(exit);
            record.ended = Some(ended);
        })
    }

    /// The policy gave up on the step: `on_error`, then `failed` or `parked`.
    fn give_up(&mut self, index: u8, step: &Step, failure: StepFailure) -> Result<()> {
        if let Some(on_error) = &step.on_error {
            self.on_error(index, step, on_error);
        }
        let defaults = &self.flow.defaults;
        let action = match step.error_policy.unwrap_or(defaults.error_policy) {
            ErrorPolicy::Abort => FailureAction::Abort,
            ErrorPolicy::Park => FailureAction::Park,
            ErrorPolicy::Retry => step.retry_then.unwrap_or(defaults.retry_then),
        };
        let mut info = self.stop_info(
            Some(index),
            failure_summary(index, &step.name, &failure),
            self.resume_action(),
        );
        if let Some(crate::envelope::Message::Candidate(d)) = failure.error.map(|e| e.message) {
            info.summary = Some(format!(
                "{} Inspect the existing publish plan before retrying.",
                strict::change_summary(&d, None)
            ));
            info.diagnostics = Some(*d);
        }
        let state = match action {
            FailureAction::Park => RunState::Parked,
            FailureAction::Abort => {
                info.action = None;
                RunState::Failed
            }
        };
        self.stop(state, Some(Reason::StepFailed), false, info, None, |file| {
            record_mut(file, index, &step.name).status = StepStatus::Failed;
        })
    }

    /// Best effort: its own failure is only logged (§4.3).
    fn on_error(&mut self, index: u8, step: &Step, script: &str) {
        let Ok(paths) = self.context.layout.step(index, &step.name) else {
            return;
        };
        let Ok(log) = RunLog::open(&paths.log()) else {
            return;
        };
        let spec = self.step_vars(index, step).and_then(|vars| {
            let prepared = self.prepare(index, step, &paths, vars)?;
            let script = render_shell(script, &prepared.vars)?;
            Ok(Spec::for_on_error(
                script,
                prepared.spec.cwd,
                prepared.spec.env,
            ))
        });
        match spec {
            Ok(spec) => {
                exec::run_with(
                    &spec,
                    &format!("{} on_error", step.name),
                    &log,
                    self.interrupt(),
                    |_| {},
                    &self.engine.limits,
                );
            }
            Err(_) => log.separator(&format!("{} on_error not started: setup_failed", step.name)),
        }
    }

    // ----- human gates -----------------------------------------------------

    fn human_gate(
        &mut self,
        index: u8,
        prepared: &Prepared,
        gate: &HumanGate,
        quiet: bool,
        exit: Option<i32>,
    ) -> Result<()> {
        let step = &self.flow.steps[usize::from(index) - 1];
        let label = dir_label(index, &step.name);
        let cwd = prepared.spec.cwd.to_string_lossy();
        let (command, resume, see, summary) = match gate.reason {
            Reason::OutcomeUnknown if strict::protected(self.flow, index) => (
                "git-strata status".to_owned(),
                None,
                Some(self.status_command()),
                format!(
                    "inspect the unknown outcome of step {label} before resuming with --rerun {}",
                    step.name
                ),
            ),
            Reason::OutcomeUnknown => (
                "git-strata status".to_owned(),
                None,
                Some(self.status_command()),
                format!(
                    "step {label} ended with an unknown outcome; inspect it, then resume with --rerun {0} or --skip {0}",
                    step.name
                ),
            ),
            reason => (
                format!("cd {} && {}", single_quote(&cwd), prepared.display),
                Some(self.resume_command()),
                None,
                gate_summary(&label, reason, gate),
            ),
        };
        let action = ActionRequired {
            gate: gate.gate.clone(),
            command: Some(command.clone()),
            resume,
            see,
        };
        let info = self.stop_info(Some(index), summary, action);
        let wait = Wait {
            reason: gate.reason,
            gate: gate.gate.clone(),
            commands: vec![command],
            proposals: Vec::new(),
            since: timestamp(self.engine.clock.now()),
        };
        self.stop(
            RunState::WaitingHuman,
            Some(gate.reason),
            quiet,
            info,
            Some(wait),
            |file| {
                file.cursor.phase = Phase::Gate;
                file.cursor.pgid = None;
                file.locks.retain(|l| l.scope == LockScope::Flow);
                let record = record_mut(file, index, &step.name);
                record.status = StepStatus::Blocked;
                record.exit = exit;
                record.reason = Some(gate.reason.as_str().into());
            },
        )
    }

    /// §4.11: a resumed run at a step that stopped at a gate.
    fn after_human(&mut self, index: u8, step: &Step) -> Result<()> {
        // The gate is the reason of the latest stop at `waiting_human`.
        let reason = self
            .file()
            .transitions
            .iter()
            .rev()
            .find(|t| t.to == RunState::WaitingHuman)
            .and_then(|t| t.reason);
        self.after_human = true;
        // A deps gate is checked against the proposals' state again, whatever
        // `after_human` says (§4.11): rerunning cannot tell an approval.
        if step.gate.is_some() {
            self.gate_rerun = reason;
            return self.update(|file| {
                file.cursor.attempt += 1;
                file.cursor.phase = Phase::Pending;
                file.cursor.pgid = None;
            });
        }
        match step.after_human {
            crate::AfterHuman::Rerun => {
                self.gate_rerun = reason;
                self.update(|file| {
                    file.wait = None;
                    file.cursor.attempt += 1;
                    file.cursor.phase = Phase::Pending;
                    file.cursor.pgid = None;
                })
            }
            crate::AfterHuman::AssumeDone => {
                self.finish(index, StepStatus::Ok, Some("assumed_done"))
            }
            crate::AfterHuman::Verify => {
                if self.verify(index, step) {
                    return self.finish(index, StepStatus::Ok, Some("verified"));
                }
                // Still waiting, for the same reason: no second event.
                let Some(reason) = reason else {
                    return self.fail(
                        Reason::CorruptState,
                        Some(index),
                        "the flow state does not say which gate the step stopped at".into(),
                        |_| {},
                    );
                };
                let wait = self.file().wait.clone();
                let summary = format!(
                    "step {}: verify did not confirm that the human finished",
                    dir_label(index, &step.name)
                );
                let action = ActionRequired {
                    gate: wait.as_ref().and_then(|w| w.gate.clone()),
                    command: wait.as_ref().and_then(|w| w.commands.first().cloned()),
                    resume: Some(self.resume_command()),
                    see: None,
                };
                let info = self.stop_info(Some(index), summary, action);
                let wait = wait.map(|w| Wait {
                    since: timestamp(self.engine.clock.now()),
                    ..w
                });
                self.stop(
                    RunState::WaitingHuman,
                    Some(reason),
                    true,
                    info,
                    wait,
                    |_| {},
                )
            }
        }
    }

    /// The read-only `verify` probe, with the step's timeout. Exit 0 means
    /// the human finished.
    fn verify(&mut self, index: u8, step: &Step) -> bool {
        let Some(verify) = &step.verify else {
            return false;
        };
        let Ok(paths) = self.context.layout.step(index, &step.name) else {
            return false;
        };
        let Ok(log) = RunLog::open(&paths.log()) else {
            return false;
        };
        let spec = self.step_vars(index, step).and_then(|vars| {
            let prepared = self.prepare(index, step, &paths, vars)?;
            let script = render_shell(verify, &prepared.vars)?;
            Ok(Spec::for_verify(
                script,
                prepared.spec.cwd,
                prepared.spec.env,
                prepared.spec.timeout,
            ))
        });
        let Ok(spec) = spec else {
            log.separator(&format!("{} verify not started: setup_failed", step.name));
            return false;
        };
        exec::run_with(
            &spec,
            &format!("{} verify", step.name),
            &log,
            self.interrupt(),
            |_| {},
            &self.engine.limits,
        )
        .succeeded()
    }

    // ----- resume ----------------------------------------------------------

    fn resume(&mut self, options: &Resume) -> Result<()> {
        let flow = self.flow;
        let cursor = self.file().cursor.clone();
        let index = cursor.step;
        let step = &flow.steps[usize::from(index) - 1];
        let choice = options.abort || options.rerun.is_some() || options.skip.is_some();
        // The step's last attempt started and its end was never seen: the
        // runner died (a stale `running` run), or was interrupted while the
        // step ran (`parked`, `interrupted`).
        let unknown = cursor.phase == Phase::Running;
        self.refuse_live_step()?;
        if cursor.phase == Phase::Done && (options.rerun.is_some() || options.skip.is_some()) {
            return Err(StrataError::new(
                Code::InvalidInput,
                "the step the run stopped at has already finished",
            )
            .with_detail(json!({"reason": "flow_resume_step", "step": step.name})));
        }

        if self.file().state == RunState::Queued {
            // Its runner died before the run started. Record that stop first,
            // so that the choices apply to it like to any other stopped run.
            let info = self.stop_info(None, "the runner stopped".into(), self.resume_action());
            self.stop(
                RunState::Parked,
                Some(Reason::Interrupted),
                true,
                info,
                None,
                |_| {},
            )?;
        }
        if self.file().state == RunState::Running {
            if unknown && step.idempotent && !choice {
                self.update(|file| {
                    file.cursor.attempt += 1;
                    file.cursor.phase = Phase::Pending;
                    file.cursor.pgid = None;
                    file.locks.retain(|l| l.scope == LockScope::Flow);
                })?;
            } else if unknown {
                let mut summary = format!(
                    "the runner stopped while step {} was running. Inspect it, then resume with --rerun {}",
                    dir_label(index, &step.name),
                    step.name
                );
                if !strict::protected(flow, index) {
                    summary.push_str(&format!(" or --skip {}", step.name));
                }
                let action = ActionRequired {
                    gate: Some("inspect".into()),
                    command: Some(self.status_command()),
                    resume: None,
                    see: None,
                };
                let info = self.stop_info(Some(index), summary, action);
                let wait = Wait {
                    reason: Reason::StepInterrupted,
                    gate: Some("inspect".into()),
                    commands: vec![self.status_command()],
                    proposals: Vec::new(),
                    since: timestamp(self.engine.clock.now()),
                };
                // A human who already chose is not woken up for it.
                self.stop(
                    RunState::WaitingHuman,
                    Some(Reason::StepInterrupted),
                    choice,
                    info,
                    Some(wait),
                    |file| {
                        file.cursor.phase = Phase::Gate;
                        file.cursor.pgid = None;
                        record_mut(file, index, &step.name).status = StepStatus::Blocked;
                    },
                )?;
                if !choice {
                    return Ok(());
                }
            } else if choice {
                // The choices apply to a stopped run: record the stop first.
                let info = self.stop_info(
                    Some(index),
                    "the runner stopped".into(),
                    self.resume_action(),
                );
                self.stop(
                    RunState::Parked,
                    Some(Reason::Interrupted),
                    true,
                    info,
                    None,
                    |_| {},
                )?;
            }
        }

        if self.file().state == RunState::Running && self.file().queue.is_some() {
            // It waits its turn again unless it still holds the lock. Unlike
            // `stop`, this neither suspends nor releases that.
            let info = self.stop_info(None, "the runner stopped".into(), self.resume_action());
            self.store.transition(
                self.engine.clock,
                RunState::Parked,
                Some(Reason::Interrupted),
                info,
                true,
                |_| {},
            )?;
        }

        let now = self.engine.clock.now();
        let today = self.engine.clock.local(now)?.date();
        if !self.file().state.is_stopped() {
            self.update(|file| file.day_anchor = today)?;
        } else {
            let stopped_for = self.file().transitions.last().and_then(|t| t.reason);
            let phase = self.file().cursor.phase;
            if options.abort {
                let info = TransitionInfo {
                    action: None,
                    ..self.stop_info(
                        Some(index),
                        "aborted by flow resume --abort".into(),
                        ActionRequired::default(),
                    )
                };
                return self.stop(
                    RunState::Failed,
                    Some(Reason::Aborted),
                    false,
                    info,
                    None,
                    |_| {},
                );
            }
            // Only a step marked idempotent is started again on its own.
            let must_choose = stopped_for.is_some_and(Reason::needs_choice)
                || (phase == Phase::Running && !step.idempotent);
            if must_choose && options.rerun.is_none() && options.skip.is_none() {
                let message = if strict::protected(flow, index) {
                    "the outcome is unknown. Inspect it before using --rerun on this required step"
                } else {
                    "the step's outcome is unknown; resume with --rerun or --skip"
                };
                return Err(
                    StrataError::new(Code::InvalidInput, message).with_detail(json!({
                        "reason": "flow_resume_choice", "run_id": self.run_id(), "step": step.name,
                    })),
                );
            }
            let skip = options.skip.is_some();
            let rerun = options.rerun.is_some() || phase == Phase::Running;
            // At a gate without a choice, `after_human` still needs the wait.
            let keep_wait = phase == Phase::Gate && !skip && !rerun;
            let info = TransitionInfo {
                step: Some(dir_label(index, &step.name)),
                ..TransitionInfo::default()
            };
            let queue = self.file().queue.map(|q| Queue::new(q.settle_secs, now));
            self.store.transition(
                self.engine.clock,
                if queue.is_some() {
                    RunState::Queued
                } else {
                    RunState::Running
                },
                None,
                info,
                false,
                |file| {
                    file.day_anchor = today;
                    file.queue = queue;
                    if !keep_wait {
                        file.wait = None;
                    }
                    file.locks.retain(|l| l.scope == LockScope::Flow);
                    if skip {
                        file.cursor.phase = Phase::Done;
                        file.cursor.pgid = None;
                        let record = record_mut(file, index, &step.name);
                        record.status = StepStatus::Skipped;
                        record.reason = Some("skip_on_resume".into());
                    } else if rerun {
                        if phase != Phase::Pending {
                            file.cursor.attempt += 1;
                        }
                        file.cursor.phase = Phase::Pending;
                        file.cursor.pgid = None;
                        record_mut(file, index, &step.name).status = StepStatus::Pending;
                    }
                },
            )?;
            self.resumed = stopped_for;
            self.after_human = phase == Phase::Gate && !skip;
        }
        if self.take_flow_lock()? && self.prewait()? {
            self.drive()?;
        }
        Ok(())
    }

    // ----- locks -----------------------------------------------------------

    fn enter_running(&mut self) -> Result<()> {
        if self.store.file().state == RunState::Queued {
            self.store.transition(
                self.engine.clock,
                RunState::Running,
                None,
                TransitionInfo::default(),
                false,
                |_| {},
            )?;
        }
        Ok(())
    }

    /// Take the flow lock (again). `false` once the run is parked for it.
    fn acquire_flow_lock(&mut self) -> Result<bool> {
        let Some(name) = self.flow.lock.clone() else {
            return Ok(true);
        };
        // The flow has no lock wait of its own: one attempt.
        match self.acquire(&name, LockScope::Flow, None, 0) {
            Acquired::Lease(lease_id) => {
                self.update(|file| {
                    file.locks.retain(|l| l.scope != LockScope::Flow);
                    file.locks.push(LockRecord {
                        name,
                        scope: LockScope::Flow,
                        lease_id,
                        state: LockState::Active,
                    });
                })?;
                Ok(true)
            }
            Acquired::Unavailable(e) => {
                self.park_lock_refused(&name, &e)?;
                Ok(false)
            }
            Acquired::Interrupted => {
                self.park(Reason::Interrupted, None, |_| {})?;
                Ok(false)
            }
        }
    }

    fn acquire(
        &mut self,
        name: &str,
        scope: LockScope,
        step: Option<&str>,
        wait_secs: u64,
    ) -> Acquired {
        let clock = self.engine.clock;
        let deadline = clock.now() + Duration::from_secs(wait_secs);
        loop {
            let request = LockRequest {
                name,
                scope,
                run_id: &self.store.file().run_id,
                flow: &self.flow.name,
                step,
            };
            match self.engine.locks.acquire(&request) {
                Ok(lease) => return Acquired::Lease(lease),
                Err(e) if e.code == Code::Busy && clock.now() + LOCK_RETRY <= deadline => {
                    if !self.pause(LOCK_RETRY) {
                        return Acquired::Interrupted;
                    }
                }
                Err(e) => return Acquired::Unavailable(e),
            }
        }
    }

    fn park_lock_lost(&mut self, name: &str, index: Option<u8>) -> Result<()> {
        let summary = format!("lock `{name}` was lost");
        self.park_lock(Reason::LockLost, name, index, summary)
    }

    /// The flow lock was not granted.
    fn park_lock_refused(&mut self, name: &str, error: &StrataError) -> Result<()> {
        let summary = lock_refusal(name, error);
        self.park_lock(Reason::LockUnavailable, name, None, summary)
    }

    fn park_lock(
        &mut self,
        reason: Reason,
        name: &str,
        index: Option<u8>,
        summary: String,
    ) -> Result<()> {
        let quiet = self.resumed == Some(reason);
        let info = self.stop_info(index, summary, self.resume_action());
        let name = name.to_owned();
        self.stop(RunState::Parked, Some(reason), quiet, info, None, |file| {
            // Not ours any more: neither suspended nor released.
            file.locks.retain(|l| l.name != name);
        })
    }

    // ----- transitions -----------------------------------------------------

    fn resume_action(&self) -> ActionRequired {
        ActionRequired {
            gate: None,
            command: Some(self.resume_command()),
            resume: Some(self.resume_command()),
            see: None,
        }
    }

    fn stop_info(
        &self,
        index: Option<u8>,
        summary: String,
        action: ActionRequired,
    ) -> TransitionInfo {
        TransitionInfo {
            step: index.map(|i| dir_label(i, &self.flow.steps[usize::from(i) - 1].name)),
            summary: Some(summary),
            diagnostics: None,
            action: Some(action),
            verdict: None,
            also: None,
        }
    }

    fn park(
        &mut self,
        reason: Reason,
        index: Option<u8>,
        change: impl FnOnce(&mut RunFile),
    ) -> Result<()> {
        // A cancel that came too late to stop the step: it is applied once the
        // step is gone, and the lock stays with the run until then.
        let canceled = reason == Reason::Interrupted && is_cancel_requested(&self.context.layout);
        if canceled && self.file().live_step().is_none() {
            return self.cancel(index, change);
        }
        let summary = match reason {
            Reason::Interrupted => "the runner was interrupted".to_owned(),
            other => other.as_str().to_owned(),
        };
        let info = self.stop_info(index, summary, self.resume_action());
        self.stop(RunState::Parked, Some(reason), false, info, None, change)
    }

    fn fail(
        &mut self,
        reason: Reason,
        index: Option<u8>,
        summary: String,
        change: impl FnOnce(&mut RunFile),
    ) -> Result<()> {
        let info = TransitionInfo {
            action: None,
            ..self.stop_info(index, summary, ActionRequired::default())
        };
        self.stop(RunState::Failed, Some(reason), false, info, None, change)
    }

    fn complete(&mut self) -> Result<()> {
        let count = self.flow.steps.len();
        let info = TransitionInfo {
            summary: Some(format!("all {count} steps finished")),
            ..TransitionInfo::default()
        };
        self.stop(RunState::Completed, None, false, info, None, |_| {})
    }

    /// Record the transition (with the lock changes it implies) in one write,
    /// then suspend or release the locks, then send its event.
    fn stop(
        &mut self,
        to: RunState,
        reason: Option<Reason>,
        quiet: bool,
        mut info: TransitionInfo,
        wait: Option<Wait>,
        change: impl FnOnce(&mut RunFile),
    ) -> Result<()> {
        let terminal = to.is_terminal();
        if matches!(to, RunState::Parked | RunState::Failed) {
            let diagnostics = info.diagnostics.get_or_insert_default();
            if let Some((number, name)) = info.step.as_deref().and_then(|s| s.split_once('-'))
                && let Ok(index) = number.parse()
                && let Ok(paths) = self.context.layout.step(index, name)
                && fs::symlink_metadata(paths.log()).is_ok_and(|m| m.is_file())
            {
                diagnostics.log_path = paths.log().to_str().map(str::to_owned);
            }
        }
        let mut held = Vec::new();
        let seq = self
            .store
            .transition(self.engine.clock, to, reason, info, quiet, |file| {
                change(file);
                file.wait = wait;
                // A step lock is released as soon as its attempt ends; only the
                // flow lock is still held here.
                held = file
                    .locks
                    .iter()
                    .filter(|l| l.scope == LockScope::Flow)
                    .cloned()
                    .collect();
                if terminal {
                    file.locks.clear();
                } else {
                    file.locks.retain(|l| l.scope == LockScope::Flow);
                    for lock in &mut file.locks {
                        lock.state = LockState::Suspended;
                    }
                }
            })?;
        let hold = self.flow.lock_hold_secs;
        for lock in held {
            let lease = lock.lease_id.as_deref();
            let _ = if terminal {
                self.engine.locks.release(&lock.name, lease)
            } else {
                self.engine.locks.suspend(&lock.name, lease, hold)
            };
        }
        self.store
            .deliver(self.engine.clock, seq, self.engine.notifier)?;
        Ok(())
    }

    // ----- step bookkeeping ------------------------------------------------

    /// Mark the step skipped, or done by a human, without running it. A
    /// milestone step done by a human still sends `step.completed`.
    fn finish(&mut self, index: u8, status: StepStatus, reason: Option<&str>) -> Result<()> {
        let step = &self.flow.steps[usize::from(index) - 1];
        let name = step.name.clone();
        let ended = timestamp(self.engine.clock.now());
        let reason = reason.map(str::to_owned);
        let change = move |file: &mut RunFile| {
            file.wait = None;
            file.cursor.phase = Phase::Done;
            file.cursor.pgid = None;
            let record = record_mut(file, index, &name);
            record.status = status;
            record.reason = reason;
            record.ended = Some(ended);
        };
        if !(step.milestone && status == StepStatus::Ok) {
            return self.update(change);
        }
        let seq = self.store.step_event(self.engine.clock, index, change)?;
        self.store
            .deliver(self.engine.clock, seq, self.engine.notifier)?;
        Ok(())
    }

    fn complete_step(
        &mut self,
        index: u8,
        step: &Step,
        reason: Option<&str>,
        exit: Option<i32>,
        captured: Vec<(String, String)>,
        verdict: Option<String>,
    ) -> Result<()> {
        let ended = timestamp(self.engine.clock.now());
        let reason = reason.map(str::to_owned);
        let name = step.name.clone();
        let protected = strict::protected(self.flow, index);
        let change = move |file: &mut RunFile| {
            file.vars.extend(captured);
            if verdict.is_some() {
                file.verdict = verdict;
            }
            file.cursor.phase = Phase::Done;
            file.cursor.pgid = None;
            file.locks.retain(|l| l.scope == LockScope::Flow);
            let evidence = file.evidence.clone().filter(|_| protected);
            let record = record_mut(file, index, &name);
            record.evidence = evidence;
            record.status = StepStatus::Ok;
            record.reason = reason;
            record.signal = None;
            record.exit = exit;
            record.error = None;
            record.ended = Some(ended);
        };
        if !step.milestone {
            return self.update(change);
        }
        let seq = self.store.step_event(self.engine.clock, index, change)?;
        self.store
            .deliver(self.engine.clock, seq, self.engine.notifier)?;
        Ok(())
    }

    /// The step directory, its log, and the previous attempt's files moved
    /// aside (§3.2).
    fn step_files(&self, index: u8, step: &Step, attempt: u32) -> Result<(StepPaths, RunLog)> {
        let layout = &self.context.layout;
        directory(&layout.steps())?;
        let paths = layout.step(index, &step.name)?;
        directory(paths.dir())?;
        if let Some(previous) = attempt.checked_sub(1).and_then(NonZeroU32::new) {
            for (current, archived) in [
                (paths.verdict(), paths.archived_verdict(previous)),
                (paths.output(), paths.archived_output(previous)),
            ] {
                match fs::symlink_metadata(&current) {
                    Ok(_) => rename_exclusive(&current, &archived).map_err(io_error)?,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(io_error(e)),
                }
            }
        }
        let log = RunLog::open(&paths.log())?;
        Ok((paths, log))
    }

    /// `input.json` (§3.3). Only identifying values go into `vars`; the
    /// flow's variables may be sensitive and stay in `run.json`.
    fn write_input(&self, index: u8, step: &Step, prepared: &Prepared) -> Result<()> {
        let layout = &self.context.layout;
        let previous = self
            .file()
            .steps
            .iter()
            .rev()
            .filter(|r| r.index < index && r.status == StepStatus::Ok)
            .filter_map(|r| layout.step(r.index, &r.name).ok())
            .map(|p| p.output())
            .find(|p| p.is_file());
        let mut inputs = Vec::new();
        if let Some(path) = &previous {
            inputs.push(Input {
                name: "previous".into(),
                kind: InputKind::Markdown,
                path: path.clone(),
            });
        }
        if let Some(workspace) = &prepared.workspace {
            inputs.push(Input {
                name: "workspace".into(),
                kind: InputKind::Dir,
                path: workspace.clone(),
            });
        }
        let vars = [
            "run_id",
            "flow",
            "step_name",
            "step_index",
            "session_id",
            "ticket",
            "repo",
            "branch",
        ]
        .into_iter()
        .filter_map(|key| {
            let value = prepared.vars.get(key)?;
            (!value.is_empty() && value.len() <= 1024).then(|| (key.to_owned(), value.clone()))
        })
        .collect();
        let input = StepInput {
            schema_version: HANDOFF_SCHEMA,
            run_id: self.run_id().clone(),
            step: strata_handoff::Step {
                index,
                name: step.name.clone(),
            },
            created: timestamp(self.engine.clock.now()),
            instructions: previous.unwrap_or_else(|| layout.manifest()),
            inputs,
            vars,
            expects: StepExpects {
                output: OUTPUT.into(),
                verdict: VERDICT.into(),
            },
        };
        layout.write_step_input(&input)
    }

    /// The variables a step's templates see (§4.4): the run's variables and
    /// captures, then every built-in, resolved now.
    fn step_vars(&mut self, index: u8, step: &Step) -> Result<BTreeMap<String, String>> {
        self.command_vars(index, step, false)
    }

    fn command_vars(
        &mut self,
        index: u8,
        step: &Step,
        source_session: bool,
    ) -> Result<BTreeMap<String, String>> {
        let context = self.context;
        let layout = &context.layout;
        let file = self.store.file();
        let now = self.engine.clock.now();
        let local = self.engine.clock.local(now)?;
        let step_dir = layout.step(index, &step.name)?.dir().to_path_buf();
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let mut vars = file.vars.clone();
        let mut set = |key: &str, value: String| {
            vars.insert(key.to_owned(), value);
        };
        set("run_id", file.run_id.to_string());
        set("flow", file.flow.clone());
        set("handoff_dir", path(layout.run_dir()));
        set("handoff_manifest", path(&layout.manifest()));
        set("step_name", step.name.clone());
        set("step_index", index.to_string());
        set("step_dir", path(&step_dir));
        set(
            "session_id",
            file.session
                .as_ref()
                .map_or_else(String::new, ToString::to_string),
        );
        set(
            "session_dir",
            context
                .session_dir
                .as_deref()
                .map_or_else(String::new, path),
        );
        set("ticket", file.ticket.clone().unwrap_or_default());
        set("branch", context.branch.clone().unwrap_or_default());
        set("strata_bin", path(&context.strata_bin));
        set("home", path(&context.home));
        set("date", local.date().to_string());
        set(
            "now",
            serde_rfc3339::format(&timestamp(now).0)
                .map_err(|_| StrataError::new(Code::Unknown, "cannot format the current time"))?,
        );
        set(
            "verdict",
            file.verdict.clone().unwrap_or_else(|| "{}".into()),
        );
        let protected = strict::protected(self.flow, index);
        let repo = step
            .repo
            .as_ref()
            .or_else(|| self.flow.repo.as_ref().filter(|_| protected));
        match repo {
            Some(repo) if protected && !source_session => {
                let e = file
                    .evidence
                    .as_ref()
                    .ok_or_else(|| crate::run::corrupt("missing candidate inputs"))?;
                let root = self.candidate_root(&e.version);
                let inputs = root.join("inputs");
                set("repo", repo.to_string());
                set("session_dir", path(&inputs.join("src")));
                set("repo_dir", path(&inputs.join("src").join(repo.as_str())));
                set("repo_main", path(&inputs.join("base").join(repo.as_str())));
            }
            Some(repo) => {
                let paths = self.engine.host.repo_paths(repo)?;
                vars.insert("repo".into(), repo.to_string());
                vars.insert("repo_dir".into(), path(&paths.workspace));
                vars.insert("repo_main".into(), path(&paths.main));
            }
            None => {
                for key in ["repo", "repo_dir", "repo_main"] {
                    vars.insert(key.into(), String::new());
                }
            }
        }
        if refers_to(step, "origin_head") {
            vars.insert("origin_head".into(), self.engine.host.origin_head()?);
        }
        Ok(vars)
    }

    /// Render the step's command, `cwd` and environment.
    fn prepare(
        &mut self,
        index: u8,
        step: &Step,
        paths: &StepPaths,
        vars: BTreeMap<String, String>,
    ) -> Result<Prepared> {
        let workspace = vars
            .get("repo_dir")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let default_cwd = workspace
            .clone()
            .unwrap_or_else(|| paths.dir().to_path_buf());
        let cwd = match &step.cwd {
            // An absolute result replaces the default; a relative one is
            // taken from it.
            Some(cwd) => default_cwd.join(render_raw(cwd, &vars)?),
            None => default_cwd,
        };
        let (program, display) = match (&step.run, &step.command) {
            (Some(run), _) => {
                let script = render_shell(run, &vars)?;
                (Program::Shell(script.clone()), script)
            }
            (None, Some(command)) => {
                let args = step
                    .args
                    .iter()
                    .flatten()
                    .map(|arg| render_raw(arg, &vars))
                    .collect::<Result<Vec<_>>>()?;
                let mut display = shell_quote(command).into_owned();
                for arg in &args {
                    display.push(' ');
                    display.push_str(&shell_quote(arg));
                }
                let program = if command == "git-strata" {
                    self.context.strata_bin.clone()
                } else {
                    PathBuf::from(command)
                };
                (Program::Argv { program, args }, display)
            }
            (None, None) => {
                return Err(StrataError::new(
                    Code::Unsupported,
                    "the step has no command this runner can start",
                ));
            }
        };
        let mut env = self.child_env(index, step, &vars)?;
        if strict::protected(self.flow, index)
            && let Some(e) = &self.file().evidence
        {
            let root = self.candidate_root(&e.version);
            if let Some(repo) = vars.get("repo") {
                env.insert("STRATA_REPO".into(), repo.clone());
            }
            if cwd.starts_with(root.join("inputs")) {
                let out = root.join("out");
                for key in [
                    "STRATA_FLOW_OUTPUT_DIR",
                    "TMPDIR",
                    "TMP",
                    "TEMP",
                    "CARGO_TARGET_DIR",
                ] {
                    env.insert(key.into(), out.to_string_lossy().into_owned());
                }
                env.insert(
                    "STRATA_FLOW_DIFF".into(),
                    root.join("inputs/diff.json").to_string_lossy().into_owned(),
                );
                env.insert("STRATA_FLOW_PLAN_ID".into(), e.version.plan_id.to_string());
            }
        }
        let defaults = &self.flow.defaults;
        let spec = Spec {
            program,
            cwd,
            env,
            timeout: Duration::from_secs(step.timeout_secs.unwrap_or(defaults.timeout_secs)),
            capture: step
                .capture
                .as_ref()
                .map(|_| step.capture_mode.unwrap_or(defaults.capture_mode)),
        };
        Ok(Prepared {
            vars,
            spec,
            display,
            envelope_required: step.command.as_deref() == Some("git-strata"),
            workspace,
        })
    }

    /// `env` (the flow's, overridden by the step's), then the runner's own
    /// variables (§4.4), which static validation keeps out of `env`.
    fn child_env(
        &self,
        index: u8,
        step: &Step,
        vars: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        let mut merged = self.flow.env.clone();
        merged.extend(step.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        let host = &*self.engine.host;
        let lookup = |name: &str| host.env_var(name);
        let mut env = merged
            .into_iter()
            .map(|(key, value)| Ok((key, render_env(&value, vars, &lookup)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let layout = &self.context.layout;
        let file = self.store.file();
        env.insert("STRATA_FLOW_RUN_ID".into(), file.run_id.to_string());
        env.insert("STRATA_FLOW_NAME".into(), file.flow.clone());
        env.insert("STRATA_FLOW_STEP".into(), step.name.clone());
        env.insert(
            "STRATA_HANDOFF_DIR".into(),
            layout.run_dir().to_string_lossy().into_owned(),
        );
        env.insert(
            "STRATA_STEP_DIR".into(),
            layout
                .step(index, &step.name)?
                .dir()
                .to_string_lossy()
                .into_owned(),
        );
        if let Some(session) = &file.session {
            env.insert("STRATA_SESSION".into(), session.to_string());
            if let Some(repo) = &step.repo {
                env.insert("STRATA_REPO".into(), repo.to_string());
            }
        }
        Ok(env)
    }
}

/// The step's record, created on first use. `name` is only needed then.
fn record_mut<'f>(file: &'f mut RunFile, index: u8, name: &str) -> &'f mut StepRecord {
    let at = match file.steps.binary_search_by_key(&index, |r| r.index) {
        Ok(at) => at,
        Err(at) => {
            file.steps.insert(
                at,
                StepRecord {
                    evidence: None,
                    index,
                    name: name.to_owned(),
                    status: StepStatus::Pending,
                    reason: None,
                    attempts: 0,
                    exit: None,
                    signal: None,
                    error: None,
                    started: None,
                    ended: None,
                    event: None,
                },
            );
            at
        }
    };
    &mut file.steps[at]
}

fn dir_label(index: u8, name: &str) -> String {
    step_dir_name(index, name).unwrap_or_else(|_| format!("{index:02}-{name}"))
}

fn exit_code(outcome: &Outcome) -> Option<i32> {
    match outcome.exit {
        Some(exec::Exit::Code(code)) => Some(code),
        _ => None,
    }
}

/// Whether the template names `root`.
fn names_root(source: &str, root: &str) -> bool {
    scan_template(source).is_ok_and(|exprs| exprs.iter().any(|e| e.reference.root() == root))
}

/// Whether any template of the step names `root`.
fn refers_to(step: &Step, root: &str) -> bool {
    let mut sources: Vec<&str> = Vec::new();
    sources.extend(step.run.as_deref());
    sources.extend(step.args.iter().flatten().map(String::as_str));
    sources.extend(step.cwd.as_deref());
    sources.extend(step.env.values().map(String::as_str));
    sources.extend(step.on_error.as_deref());
    sources.extend(step.verify.as_deref());
    sources.extend(step.capture_after.iter().map(|c| c.run.as_str()));
    let in_templates = sources.into_iter().any(|source| names_root(source, root));
    in_templates
        || step.when.as_deref().is_some_and(|when| {
            When::parse(when).is_ok_and(|w| w.references().iter().any(|r| r.root() == root))
        })
}

fn read_verdict(
    paths: &StepPaths,
    run_id: &RunId,
    index: u8,
    name: &str,
) -> Result<Option<(StepVerdict, String)>> {
    let verdict = match StepVerdict::read(&paths.verdict()) {
        Ok(verdict) => verdict,
        Err(e) if e.code == Code::NoSuchPath => return Ok(None),
        Err(e) => return Err(e),
    };
    if verdict.run_id != *run_id || verdict.step.index != index || verdict.step.name != name {
        return Err(StrataError::new(
            Code::InvalidInput,
            "the verdict belongs to another step",
        ));
    }
    let text = serde_json::to_string(&verdict)
        .map_err(|_| StrataError::new(Code::Unknown, "cannot encode the verdict"))?;
    Ok(Some((verdict, text)))
}

fn failure_summary(index: u8, name: &str, failure: &StepFailure) -> String {
    let mut text = format!("step {} failed: {}", dir_label(index, name), failure.reason);
    if let Some(error) = &failure.error {
        text.push_str(&error_suffix(error));
    }
    text
}

/// ` (<code> / <reason>)`. An error's message can hold paths and values, and
/// summaries go to webhooks.
fn error_suffix(error: &StepError) -> String {
    match &error.reason {
        Some(reason) => format!(" ({} / {reason})", error.code),
        None => format!(" ({})", error.code),
    }
}

fn lock_refusal(name: &str, error: &StrataError) -> String {
    let error = StepError::of_error(error);
    match error.reason.as_deref() {
        Some("flow_lock_held") => format!("lock `{name}` is held by another run"),
        Some("flow_lock_queued") => format!("lock `{name}` is reserved for a queued run"),
        _ => format!("lock `{name}` was not granted{}", error_suffix(&error)),
    }
}

fn gate_summary(label: &str, reason: Reason, gate: &HumanGate) -> String {
    let command = gate.gate.as_deref().unwrap_or("a gated command");
    let sub = gate
        .sub_reason
        .as_deref()
        .map_or_else(String::new, |r| format!(" ({r})"));
    match reason {
        Reason::NotTty => format!("step {label}: `{command}` needs a human at a terminal"),
        Reason::NotConfirmed => {
            format!("step {label}: `{command}` was not confirmed{sub}; run it in a terminal")
        }
        Reason::ConfirmUnavailable => {
            format!("step {label}: confirmation for `{command}` is unavailable{sub}")
        }
        other => format!("step {label}: {}", other.as_str()),
    }
}

fn cutoff_summary(check: CutoffCheck, cutoff: Cutoff) -> String {
    match check {
        CutoffCheck::DayRolled => format!(
            "the local date is no longer the run's day; resume on a later day before {cutoff}"
        ),
        _ => {
            format!("the cutoff {cutoff} has passed; resume after local midnight, before {cutoff}")
        }
    }
}
