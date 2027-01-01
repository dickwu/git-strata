//! `flow/run.json` (§4.12) and the runner's `flow/run.lock`.
//!
//! The file is engine private, `0600` in the `0700` handoff directory, and
//! rewritten atomically on every change (temporary file, fsync, rename,
//! directory fsync). It may hold sensitive variable values, so nothing here
//! prints them, and [`RunFile`]'s `Debug` shows only variable names.
//!
//! **Write before send (§1.4).** A transition is first written with
//! `notify: "pending"`, then sent, then rewritten as `"sent"`. Its event ID
//! is `<run_id>.<seq>`, so a resend after a crash is deduplicated by the
//! daemon. [`RunStore::flush`] resends everything still pending.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_handoff::layout::{DIR_MODE, step_dir_name, valid_step_name};
use strata_handoff::{
    CandidateVersion, EVIDENCE_SCHEMA, HandoffFile, Layout, Manifest, StepStatus, Timestamp,
    io_error,
};
use strata_types::{Code, FlowDiagnostics, PlanId, RunId, SessionId, StrataError};

use crate::cutoff::{Clock, LocalDate};
use crate::envelope::StepError;
use crate::prewait::{before_this_boot, process_identity, same_process_alive};
use crate::state::{EVENT_STEP_COMPLETED, Reason, RunState, check_transition};
use crate::{Flow, Result, SCHEMA_VERSION};

const FILE_MODE: u32 = 0o600;
static SEQ: AtomicU64 = AtomicU64::new(0);

/// §4.12. `schema_version`, `run_id` and `state` come first: handoff
/// retention reads only that header.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFile {
    pub schema_version: u64,
    pub run_id: RunId,
    pub state: RunState,
    pub flow: String,
    /// The highest sequence number handed out, to a transition or a
    /// `step.completed` event.
    pub seq: u64,
    pub created: Timestamp,
    pub updated: Timestamp,
    pub day_anchor: LocalDate,
    pub session: Option<SessionId>,
    pub ticket: Option<String>,
    pub cursor: Cursor,
    pub steps: Vec<StepRecord>,
    /// User variables, `--var` presets and captured values. Sensitive.
    pub vars: BTreeMap<String, String>,
    /// The built-in `verdict`: the text of the latest `verdict.json` a step
    /// produced, or `None` before any.
    pub verdict: Option<String>,
    /// Current strict round. Absent before preparation and during recapture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    /// `--skip`.
    pub skip: BTreeSet<String>,
    pub locks: Vec<LockRecord>,
    /// Why a `waiting_human` or `parked` run waits, and what to run.
    pub wait: Option<Wait>,
    pub transitions: Vec<Transition>,
    /// `--wait-pid` / `wait_until` before step 1. Absent for runs without
    /// a pre-wait, and in files written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewait: Option<Prewait>,
    /// The run waits its turn for the flow lock (`--queue`), also when it is
    /// resumed. Absent for every other run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<Queue>,
}

/// Copied onto a successful required step in the same write as its result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub run_id: RunId,
    pub round: u8,
    pub scope: String,
    pub version: CandidateVersion,
}

/// A run's place in the daemon's FIFO queue for the flow lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Queue {
    /// How long the lock must have been free before this run takes it.
    pub settle_secs: u32,
    /// When this wait began, in milliseconds since 1970. The daemon orders
    /// waiters by it. Resuming a stopped run begins a new wait.
    pub since_ms: u64,
}

impl Queue {
    pub(crate) fn new(settle_secs: u32, now: SystemTime) -> Self {
        let since = now.duration_since(SystemTime::UNIX_EPOCH);
        Self {
            settle_secs,
            since_ms: since.map_or(0, |d| d.as_millis() as u64),
        }
    }
}

/// `--wait-pid <pid>`, captured when `flow run` starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitPid {
    pub pid: u32,
    /// The process start time at `flow run`; `None` if it had already
    /// exited (then treated as finished) or could not be read.
    pub start: Option<String>,
    /// [`process_identity`] at `flow run`. `None` if it had already exited, and
    /// in files written before it was recorded.
    ///
    /// [`process_identity`]: crate::prewait::process_identity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Seconds to wait after the process exits (`--settle-secs`).
    #[serde(default)]
    pub settle_secs: u64,
    /// The process had already exited (or was a zombie) at `flow run`.
    #[serde(default)]
    pub gone_at_start: bool,
}

/// Where the pre-wait before step 1 is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrewaitPhase {
    /// Not started yet (queued for the lock, or not yet reached).
    #[default]
    Pending,
    WaitPid,
    WaitPidSettle,
    WaitUntil,
    WaitUntilSettle,
    Done,
}

impl PrewaitPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::WaitPid => "wait_pid",
            Self::WaitPidSettle => "wait_pid_settle",
            Self::WaitUntil => "wait_until",
            Self::WaitUntilSettle => "wait_until_settle",
            Self::Done => "done",
        }
    }
}

/// The pre-wait recorded in `run.json`, shown by `flow status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prewait {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_pid: Option<WaitPid>,
    #[serde(default)]
    pub wait_until: bool,
    pub phase: PrewaitPhase,
    /// Human-readable description of what the run is waiting for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    /// `wait_until` probes run so far.
    #[serde(default)]
    pub probes: u32,
    /// Exit code of the last `wait_until` probe, if it exited normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<i32>,
}

impl RunFile {
    /// A stop can name a different step from the next one to run.
    pub fn step_by_label(&self, label: &str) -> Option<&StepRecord> {
        let (n, name) = label.split_once('-')?;
        let index = n.parse::<u8>().ok()?;
        self.steps
            .iter()
            .find(|r| r.index == index && r.name == name)
    }

    fn stop_diagnostics(
        &self,
        mut d: FlowDiagnostics,
        step: Option<&str>,
        reason: Option<Reason>,
    ) -> FlowDiagnostics {
        if d.plan_id.is_none() {
            d.plan_id = self.evidence.as_ref().map(|e| e.version.plan_id.clone());
        }
        // A cutoff, lock wait, interrupt before spawn or manual abort can
        // follow a previous failure at this cursor. Never reuse its error.
        let Some(record) = step
            .and_then(|s| self.step_by_label(s))
            .filter(|s| match reason {
                Some(Reason::StepFailed | Reason::CorruptState | Reason::ReviewRoundsExhausted) => {
                    s.status == StepStatus::Failed
                }
                Some(Reason::Interrupted) => s.reason.as_deref() == Some("interrupted"),
                _ => false,
            })
        else {
            return d;
        };
        d.step_reason.clone_from(&record.reason);
        d.exit_code = record.exit;
        d.signal = record.signal;
        // A git-strata child exits 1 for every error. Only replace that
        // wrapper status. A timeout or signal can follow the last envelope.
        if record.exit == Some(1)
            && record.reason.as_deref() == Some("exit_status")
            && let Some(check) = record.error.as_ref().and_then(StepError::check)
            && (check.exit_code.is_some() || check.signal.is_some())
        {
            d.exit_code = check.exit_code;
            d.signal = check.signal;
        }
        d.error = record.error.as_ref().map(|e| e.for_notice(&self.vars));
        d
    }

    /// Select a review only after seeing this locator's terminal strict run.
    /// In particular, an offer can arrive before the runner saves its plan.
    pub(crate) fn completed_slot(
        &self,
        run: &RunId,
        session: &SessionId,
        plan: &PlanId,
    ) -> Result<Option<(u8, String)>> {
        if self.schema_version != EVIDENCE_SCHEMA
            || &self.run_id != run
            || self.session.as_ref() != Some(session)
        {
            return Err(corrupt("expected the selected strict flow run"));
        }
        match self.state {
            RunState::Failed | RunState::Canceled => return Ok(None),
            RunState::Completed => (),
            _ => {
                return Err(StrataError::new(Code::Busy, "the flow has not finished")
                    .with_detail(json!({"reason": "flow_running"})));
            }
        }
        let e = self
            .evidence
            .as_ref()
            .ok_or_else(|| corrupt("missing final candidate"))?;
        Ok((&e.version.plan_id == plan).then(|| (e.round, e.scope.clone())))
    }

    /// The completion time belongs to the durable transition. A later
    /// notification attempt can change `updated` without changing it.
    pub(crate) fn completed_at(&self) -> Result<SystemTime> {
        let invalid = || corrupt("invalid strict flow completion");
        if self.state != RunState::Completed
            || self.cursor.phase != Phase::Done
            || self.cursor.pgid.is_some()
            || self.wait.is_some()
            || self
                .prewait
                .as_ref()
                .is_some_and(|p| p.phase != PrewaitPhase::Done)
            || !self.locks.is_empty()
            || self.transitions.first().is_none_or(|t| t.seq != 1)
        {
            return Err(invalid());
        }
        let mut previous = None;
        for t in &self.transitions {
            let event = check_transition(t.from, t.to, t.reason).map_err(|_| invalid())?;
            // Quiet stops omit events. A recorded event must still agree
            // with the transition, regardless of notification delivery.
            if t.from != previous || (t.event.is_some() && t.event.as_deref() != event) {
                return Err(invalid());
            }
            previous = Some(t.to);
        }
        let last = self.transitions.last().ok_or_else(invalid)?;
        if last.to != RunState::Completed || last.seq != self.seq {
            return Err(invalid());
        }
        Ok(last.at.0)
    }

    /// The process group of the step recorded as running, if it still has
    /// members. Only the runner that started the group may signal it: the
    /// number can have been reused since.
    pub fn live_step(&self) -> Option<i32> {
        let pgid = self.cursor.pgid?;
        let running = !self.state.is_terminal() && self.cursor.phase == Phase::Running;
        (running && group_alive(pgid)).then_some(pgid)
    }
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    let rc = unsafe { libc::killpg(pgid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

impl fmt::Debug for RunFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunFile")
            .field("run_id", &self.run_id)
            .field("state", &self.state)
            .field("flow", &self.flow)
            .field("seq", &self.seq)
            .field("day_anchor", &self.day_anchor)
            .field("cursor", &self.cursor)
            .field("steps", &self.steps)
            .field("var_names", &self.vars.keys().collect::<Vec<_>>())
            .field("skip", &self.skip)
            .field("locks", &self.locks)
            .field("wait", &self.wait)
            .field("transitions", &self.transitions)
            .finish_non_exhaustive()
    }
}

/// Where the run is. `step` is 1-based, like the step directories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub step: u8,
    pub name: String,
    /// The attempt `phase` refers to; for `pending`, the next one.
    pub attempt: u32,
    pub phase: Phase,
    /// Set once the attempt's process group exists.
    pub pgid: Option<i32>,
    pub review_round: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The step has not started its next attempt; starting it is safe.
    Pending,
    /// An attempt was started (written before the spawn).
    Running,
    /// Stopped at a human gate.
    Gate,
    /// The step is finished (`ok` or `skipped`).
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepRecord {
    pub index: u8,
    pub name: String,
    /// `pending` while running or stopped, `blocked` at a human gate.
    pub status: StepStatus,
    /// snake_case: why it was skipped, how it was completed, or why its
    /// last attempt failed.
    pub reason: Option<String>,
    pub attempts: u32,
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub error: Option<StepError>,
    pub started: Option<Timestamp>,
    pub ended: Option<Timestamp>,
    /// `step.completed` for a milestone step.
    pub event: Option<StepEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

impl StepRecord {
    pub(crate) fn set_exit(&mut self, exit: Option<crate::exec::Exit>) {
        use crate::exec::Exit;
        (self.exit, self.signal) = match exit {
            Some(Exit::Code(n)) => (Some(n), None),
            Some(Exit::Signal(n)) => (None, Some(n)),
            None => (None, None),
        };
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepEvent {
    pub seq: u64,
    pub at: Timestamp,
    pub event_id: String,
    pub notify: Notify,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockRecord {
    pub name: String,
    pub scope: LockScope,
    pub lease_id: Option<String>,
    pub state: LockState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockScope {
    Flow,
    Step,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockState {
    Active,
    Suspended,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    pub reason: Reason,
    pub gate: Option<String>,
    /// What a human runs. Rendered command lines may contain variable values.
    pub commands: Vec<String>,
    /// Pending dependency proposals (`gate: "deps"`).
    pub proposals: Vec<u64>,
    pub since: Timestamp,
}

impl fmt::Debug for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Wait")
            .field("reason", &self.reason)
            .field("gate", &self.gate)
            .field("commands", &self.commands.len())
            .field("proposals", &self.proposals)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notify {
    Pending,
    Sent,
}

/// `action_required` of the webhook payload (§2.4).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequired {
    pub gate: Option<String>,
    pub command: Option<String>,
    pub resume: Option<String>,
    pub see: Option<String>,
}

impl fmt::Debug for ActionRequired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionRequired")
            .field("gate", &self.gate)
            .field("command", &self.command.as_ref().map(|_| ".."))
            .field("resume", &self.resume)
            .field("see", &self.see)
            .finish()
    }
}

/// One row of §1.4, with what its event carries, so that a resend is
/// identical to the first send.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub seq: u64,
    /// `None` for the run's creation.
    pub from: Option<RunState>,
    pub to: RunState,
    pub reason: Option<Reason>,
    pub at: Timestamp,
    /// The step directory name, `<NN>-<name>`.
    pub step: Option<String>,
    /// `None` when the transition sends nothing: entering `running`, or a
    /// repeated stop right after `flow resume` (§4.10, §4.11).
    pub event: Option<String>,
    pub event_id: Option<String>,
    pub notify: Option<Notify>,
    pub summary: Option<String>,
    /// Snapshot before resume can replace a step record or a candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<FlowDiagnostics>,
    pub action: Option<ActionRequired>,
    /// The `verdict.json` the event projects, for `step_blocked`.
    pub verdict: Option<PathBuf>,
    /// A second event for the hooks that get no `flow.*` event of this
    /// transition: `review.blocked` (§1.4, §4.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub also: Option<String>,
}

/// What a transition's event carries besides the states.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransitionInfo {
    pub step: Option<String>,
    pub summary: Option<String>,
    pub diagnostics: Option<FlowDiagnostics>,
    pub action: Option<ActionRequired>,
    pub verdict: Option<PathBuf>,
    /// See [`Transition::also`].
    pub also: Option<String>,
}

/// One event for `webhook_emit`, built from `run.json` alone.
#[derive(Clone)]
pub struct Notice<'a> {
    pub event: &'a str,
    pub event_id: &'a str,
    pub seq: u64,
    pub run_id: &'a RunId,
    pub flow: &'a str,
    pub session: Option<&'a SessionId>,
    pub ticket: Option<&'a str>,
    /// The step directory name, `<NN>-<name>`.
    pub step: Option<String>,
    /// The state entered, or the step status for `step.completed`.
    pub status: &'a str,
    pub reason: Option<&'a str>,
    pub action_required: Option<&'a ActionRequired>,
    pub verdict: Option<&'a Path>,
    pub summary: Option<&'a str>,
    pub diagnostics: Option<&'a FlowDiagnostics>,
    /// `(from, to)` for a transition, `None` for `step.completed`.
    pub transition: Option<(Option<RunState>, RunState)>,
    /// `review.blocked`, for the hooks that this event does not reach.
    pub also: Option<&'a str>,
}

impl fmt::Debug for Notice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notice")
            .field("event", &self.event)
            .field("event_id", &self.event_id)
            .field("step", &self.step)
            .field("status", &self.status)
            .field("reason", &self.reason)
            .field("action_required", &self.action_required)
            .field("transition", &self.transition)
            .finish_non_exhaustive()
    }
}

/// `webhook_emit`, supplied by the caller (§1.5: the runner never sends HTTP
/// itself). `Ok` marks the event sent; an error leaves it pending for
/// [`RunStore::flush`]. A resend carries the same `event_id`, so the
/// receiver deduplicates it.
pub trait Notifier {
    fn emit(&mut self, notice: &Notice<'_>) -> Result<()>;
}

/// Sends nothing and reports success: for a configuration without hooks.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoNotifier;

impl Notifier for NoNotifier {
    fn emit(&mut self, _: &Notice<'_>) -> Result<()> {
        Ok(())
    }
}

pub fn event_id(run_id: &RunId, seq: u64) -> String {
    format!("{run_id}.{seq}")
}

/// Truncate to whole seconds: the wire format has second precision.
pub(crate) fn timestamp(at: SystemTime) -> Timestamp {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    Timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

pub(crate) fn corrupt(message: &str) -> StrataError {
    StrataError::new(Code::Corrupt, message).with_detail(json!({"reason": "flow_state"}))
}

impl HandoffFile for RunFile {
    const LATEST_VERSION: u64 = EVIDENCE_SCHEMA;
    /// The same limit as the manifest, so that handoff retention can read it.
    const MAX_BYTES: usize = Manifest::MAX_BYTES;
    const SCHEMA_REASON: &'static str = "flow_state";
    const SIZE_REASON: &'static str = "flow_state_size";

    fn validate(&self) -> Result<()> {
        if !matches!(self.schema_version, SCHEMA_VERSION | EVIDENCE_SCHEMA) {
            return Err(corrupt("flow state has an unexpected schema version"));
        }
        if let Some(e) = &self.evidence
            && (self.schema_version != EVIDENCE_SCHEMA
                || e.run_id != self.run_id
                || e.version.repos.is_empty()
                || !(1..=5).contains(&e.round)
                || !strata_handoff::layout::valid_scope(&e.scope))
        {
            return Err(corrupt("invalid strict flow evidence"));
        }
        if !valid_step_name(&self.flow) || self.ticket.as_ref().is_some_and(|t| t.len() > 128) {
            return Err(corrupt("flow state has an invalid flow name or ticket"));
        }
        let cursor = &self.cursor;
        if !(1..=99).contains(&cursor.step)
            || !valid_step_name(&cursor.name)
            || cursor.pgid.is_some_and(|pgid| pgid <= 1)
        {
            return Err(corrupt("flow state has an invalid cursor"));
        }
        let mut last = 0;
        for record in &self.steps {
            let event_ok = record
                .event
                .as_ref()
                .is_none_or(|e| e.seq <= self.seq && e.event_id == event_id(&self.run_id, e.seq));
            if record.index <= last
                || record.index > 99
                || !valid_step_name(&record.name)
                || (record.evidence.is_some()
                    && (record.evidence != self.evidence || record.status != StepStatus::Ok))
                || !event_ok
            {
                return Err(corrupt("flow state has an invalid step record"));
            }
            last = record.index;
        }
        let mut last = 0;
        for t in &self.transitions {
            let event_ok = match (&t.event, &t.event_id, t.notify) {
                (None, None, None) => true,
                (Some(_), Some(id), Some(_)) => *id == event_id(&self.run_id, t.seq),
                _ => false,
            };
            if t.seq <= last || t.seq > self.seq || !event_ok {
                return Err(corrupt("flow state has an invalid transition"));
            }
            last = t.seq;
        }
        if self.transitions.last().map(|t| t.to) != Some(self.state) {
            return Err(corrupt("flow state does not match its last transition"));
        }
        Ok(())
    }
}

/// `flow/resolved.json` (§4.2): the merged, validated flow, frozen when the
/// run is created. Resume uses this copy and never reloads configuration.
pub fn resolved_path(layout: &Layout) -> PathBuf {
    layout.flow().join("resolved.json")
}

/// Write `resolved.json` once (`0600`, atomic). Refuses to replace an existing
/// copy. Creates `flow/` in the existing run directory when it is missing.
pub fn freeze(layout: &Layout, flow: &Flow) -> Result<()> {
    directory(&layout.flow())?;
    let bytes = serde_json::to_vec(flow).map_err(|_| {
        StrataError::new(Code::InvalidInput, "cannot encode the resolved flow")
            .with_detail(json!({"reason": "flow_invalid"}))
    })?;
    if bytes.len() > Manifest::MAX_BYTES {
        return Err(
            StrataError::new(Code::TooLarge, "the resolved flow is too large")
                .with_detail(json!({"reason": "flow_state_size", "limit": Manifest::MAX_BYTES})),
        );
    }
    write_atomic(&resolved_path(layout), &bytes, true).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => StrataError::new(Code::Exists, "the flow run already exists")
            .with_detail(json!({"reason": "flow_exists"})),
        _ => io_error(e),
    })
}

/// Read the frozen flow. Missing: `NoSuchPath`; anything that does not
/// decode: `Corrupt` / `flow_state`. Never quotes the file's contents.
pub fn frozen(layout: &Layout) -> Result<Flow> {
    use std::io::Read;
    let path = resolved_path(layout);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(corrupt("the resolved flow is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(Manifest::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > Manifest::MAX_BYTES {
        return Err(corrupt("the resolved flow is too large"));
    }
    decode_frozen(&bytes)
}

pub(crate) fn decode_frozen(bytes: &[u8]) -> Result<Flow> {
    serde_json::from_slice(bytes).map_err(|_| corrupt("the resolved flow is not valid"))
}

/// What `flow/run.lock` says about the process that took the lock last:
/// `<pid>\n<process identity>\n`. It outlives that process. v0.3.14 writes
/// nothing.
struct Holder {
    pid: u32,
    identity: Option<String>,
}

impl Holder {
    fn read(file: &File) -> Option<Self> {
        let mut bytes = [0u8; 128];
        let n = file.read_at(&mut bytes, 0).ok()?;
        let text = std::str::from_utf8(&bytes[..n]).ok()?;
        // Without its newline a line may still be on its way.
        let mut lines = text.split_inclusive('\n').map(|l| l.strip_suffix('\n'));
        let pid = lines.next()??.parse().ok().filter(|&pid| pid > 0)?;
        let identity = lines.next().flatten().map(str::to_owned);
        Some(Self { pid, identity })
    }

    /// Not a process that has its PID by now.
    fn alive(&self) -> bool {
        same_process_alive(self.pid, self.identity.as_deref(), None)
    }

    fn before_this_boot(&self) -> bool {
        self.identity.as_deref().is_some_and(before_this_boot)
    }
}

/// The runner's liveness lock, `flow/run.lock` (§4.12): an exclusive flock
/// held for the runner's whole life. It is opened `O_CLOEXEC`, so children
/// do not inherit it, and released when this value drops or the process
/// dies.
pub struct RunLock {
    file: File,
    path: PathBuf,
    /// The last runner died with the machine, and its step with it.
    rebooted: bool,
}

impl fmt::Debug for RunLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunLock").field("path", &self.path).finish()
    }
}

impl RunLock {
    /// Take the lock without waiting, as the run's runner: the file then
    /// names this process. Held by another process: `Busy` / `flow_running`,
    /// because a live runner holds it. Creates `flow/` in the existing run
    /// directory when it is missing.
    pub fn acquire(layout: &Layout) -> Result<Self> {
        let lock = Self::hold(layout)?;
        let pid = std::process::id();
        let identity = process_identity(pid).map_or_else(String::new, |id| id + "\n");
        // Best effort: the text only helps others to find the runner.
        let _ = lock.file.set_len(0);
        let _ = lock
            .file
            .write_all_at(format!("{pid}\n{identity}").as_bytes(), 0);
        Ok(lock)
    }

    /// [`acquire`](Self::acquire) for a process that changes the run without
    /// driving it. The file goes on naming the last runner.
    pub(crate) fn hold(layout: &Layout) -> Result<Self> {
        directory(&layout.flow())?;
        let path = layout.run_lock();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(FILE_MODE)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(io_error)?;
        let meta = file.metadata().map_err(io_error)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(StrataError::new(
                Code::InvalidInput,
                "expected a regular, singly linked run lock",
            )
            .with_detail(json!({"reason": "flow_lock_file"})));
        }
        if meta.mode() & 0o7777 != FILE_MODE {
            file.set_permissions(Permissions::from_mode(FILE_MODE))
                .map_err(io_error)?;
        }
        match file.try_lock() {
            Ok(()) => {
                let rebooted = Holder::read(&file).is_some_and(|h| h.before_this_boot());
                Ok(Self {
                    file,
                    path,
                    rebooted,
                })
            }
            Err(TryLockError::WouldBlock) => Err(StrataError::new(
                Code::Busy,
                "a runner is still running this flow",
            )
            .with_detail(json!({
                "reason": "flow_running", "run_id": layout.run_id(), "retry_safe": true
            }))),
            Err(TryLockError::Error(e)) => Err(io_error(e)),
        }
    }

    /// `take`, again for up to a second while something holds the lock:
    /// `flow status` takes it for a moment to see whether there is a runner.
    pub(crate) fn patiently(take: impl Fn() -> Result<Self>) -> Result<Self> {
        let start = Instant::now();
        loop {
            match take() {
                Err(e) if e.code == Code::Busy && start.elapsed() < Duration::from_secs(1) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                result => return result,
            }
        }
    }

    fn probe(layout: &Layout) -> Option<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(layout.run_lock())
            .ok()
    }

    /// The PID of the live runner that holds `flow/run.lock`. `None` when the
    /// file is missing, unlocked, or does not name the process that wrote it.
    pub fn live_pid(layout: &Layout) -> Option<u32> {
        let file = Self::probe(layout)?;
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => {
                Holder::read(&file).filter(Holder::alive).map(|h| h.pid)
            }
            Ok(()) | Err(TryLockError::Error(_)) => None,
        }
    }

    /// The PID of the last runner, whether or not it still holds the lock.
    /// Reads the text only, so it cannot get in the way of a runner that is
    /// taking the lock.
    pub fn last_pid(layout: &Layout) -> Option<u32> {
        Some(Holder::read(&Self::probe(layout)?)?.pid)
    }

    /// [`RunFile::live_step`] of a run that this process does not drive.
    /// A step from before a reboot is gone, whatever has its number now.
    pub fn live_step(layout: &Layout, file: &RunFile) -> Option<i32> {
        let rebooted = Self::probe(layout)
            .and_then(|f| Holder::read(&f))
            .is_some_and(|h| h.before_this_boot());
        file.live_step().filter(|_| !rebooted)
    }

    /// The same for the step that the runner before this one left behind.
    pub(crate) fn step_left(&self, file: &RunFile) -> Option<i32> {
        file.live_step().filter(|_| !self.rebooted)
    }

    fn check(&self, layout: &Layout) -> Result<()> {
        if self.path != layout.run_lock() {
            return Err(StrataError::new(
                Code::InvalidInput,
                "the run lock belongs to another run",
            )
            .with_detail(json!({"reason": "flow_lock_file"})));
        }
        Ok(())
    }
}

/// `run.json` and the in-memory copy that matches it. Every change goes
/// through [`RunStore::update`]; when the write fails, the copy is rolled
/// back, so it never shows what the disk does not hold.
pub struct RunStore {
    path: PathBuf,
    file: RunFile,
}

impl fmt::Debug for RunStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunStore")
            .field("path", &self.path)
            .field("file", &self.file)
            .finish()
    }
}

impl RunStore {
    /// Write a new `run.json`. Refuses to replace one that exists.
    pub fn create(layout: &Layout, lock: &RunLock, file: RunFile) -> Result<Self> {
        lock.check(layout)?;
        if file.run_id != *layout.run_id() {
            return Err(corrupt("flow state belongs to another run"));
        }
        let path = layout.run_json();
        write_atomic(&path, &file.encode()?, true).map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => {
                StrataError::new(Code::Exists, "the flow run already exists")
                    .with_detail(json!({"reason": "flow_exists"}))
            }
            _ => io_error(e),
        })?;
        Ok(Self { path, file })
    }

    /// Read `run.json` for a runner that holds the lock. A file that does
    /// not parse or fails validation is `Corrupt` / `flow_state`; a newer
    /// schema is `Unsupported` / `handoff_schema`.
    pub fn open(layout: &Layout, lock: &RunLock) -> Result<Self> {
        lock.check(layout)?;
        let path = layout.run_json();
        let file = RunFile::read(&path).map_err(|e| match e.code {
            Code::InvalidInput => corrupt("flow state is not valid"),
            _ => e,
        })?;
        if file.run_id != *layout.run_id() {
            return Err(corrupt("flow state belongs to another run"));
        }
        Ok(Self { path, file })
    }

    pub fn file(&self) -> &RunFile {
        &self.file
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Change the file and write it, setting `updated`. On any error the
    /// change is undone in memory as well.
    pub fn update<T>(
        &mut self,
        clock: &dyn Clock,
        change: impl FnOnce(&mut RunFile) -> T,
    ) -> Result<T> {
        let saved = self.file.clone();
        let value = change(&mut self.file);
        self.file.updated = timestamp(clock.now());
        let written = self
            .file
            .encode()
            .and_then(|bytes| write_atomic(&self.path, &bytes, false).map_err(io_error));
        match written {
            Ok(()) => Ok(value),
            Err(e) => {
                self.file = saved;
                Err(e)
            }
        }
    }

    /// Record a transition with `notify: "pending"` (or no event when
    /// `quiet`), together with `change`, in one write. Returns its seq.
    /// Sending is [`RunStore::deliver`]'s job, after this returns.
    pub fn transition(
        &mut self,
        clock: &dyn Clock,
        to: RunState,
        reason: Option<Reason>,
        info: TransitionInfo,
        quiet: bool,
        change: impl FnOnce(&mut RunFile),
    ) -> Result<u64> {
        let from = self.file.state;
        let event = check_transition(Some(from), to, reason)?.filter(|_| !quiet);
        let at = timestamp(clock.now());
        self.update(clock, |file| {
            change(file);
            let diagnostics = info
                .diagnostics
                .map(|d| file.stop_diagnostics(d, info.step.as_deref(), reason));
            file.seq += 1;
            let seq = file.seq;
            file.state = to;
            file.transitions.push(Transition {
                seq,
                from: Some(from),
                to,
                reason,
                at,
                step: info.step,
                event: event.map(str::to_owned),
                event_id: event.map(|_| event_id(&file.run_id, seq)),
                notify: event.map(|_| Notify::Pending),
                summary: info.summary,
                diagnostics,
                action: info.action,
                verdict: info.verdict,
                also: info.also.filter(|_| event.is_some()),
            });
            seq
        })
    }

    /// Send the event recorded under `seq`, then mark it sent. Returns
    /// whether it was sent; an emit error leaves it pending. Only a failed
    /// write of `run.json` is an error.
    pub fn deliver(
        &mut self,
        clock: &dyn Clock,
        seq: u64,
        notifier: &mut dyn Notifier,
    ) -> Result<bool> {
        let Some(sent) = self
            .notice(seq)
            .map(|notice| notifier.emit(&notice).is_ok())
        else {
            return Ok(false);
        };
        if !sent {
            return Ok(false);
        }
        self.update(clock, |file| {
            if let Some(t) = file.transitions.iter_mut().find(|t| t.seq == seq) {
                t.notify = Some(Notify::Sent);
            }
            if let Some(e) = file
                .steps
                .iter_mut()
                .filter_map(|s| s.event.as_mut())
                .find(|e| e.seq == seq)
            {
                e.notify = Notify::Sent;
            }
        })?;
        Ok(true)
    }

    /// The seqs whose events are still pending, oldest first.
    pub fn pending(&self) -> Vec<u64> {
        let transitions = self
            .file
            .transitions
            .iter()
            .filter(|t| t.notify == Some(Notify::Pending))
            .map(|t| t.seq);
        let steps = self
            .file
            .steps
            .iter()
            .filter_map(|s| s.event.as_ref())
            .filter(|e| e.notify == Notify::Pending)
            .map(|e| e.seq);
        let mut seqs: Vec<u64> = transitions.chain(steps).collect();
        seqs.sort_unstable();
        seqs
    }

    /// Resend every pending event, oldest first (§4.12 step 8). Returns how
    /// many were sent.
    pub fn flush(&mut self, clock: &dyn Clock, notifier: &mut dyn Notifier) -> Result<usize> {
        let mut sent = 0;
        for seq in self.pending() {
            sent += usize::from(self.deliver(clock, seq, notifier)?);
        }
        Ok(sent)
    }

    /// The event recorded under `seq`, if it has one.
    pub fn notice(&self, seq: u64) -> Option<Notice<'_>> {
        let file = &self.file;
        let base = |event, event_id| Notice {
            event,
            event_id,
            seq,
            run_id: &file.run_id,
            flow: &file.flow,
            session: file.session.as_ref(),
            ticket: file.ticket.as_deref(),
            step: None,
            status: "",
            reason: None,
            action_required: None,
            verdict: None,
            summary: None,
            diagnostics: None,
            transition: None,
            also: None,
        };
        if let Some(t) = file.transitions.iter().find(|t| t.seq == seq) {
            let (event, event_id) = (t.event.as_deref()?, t.event_id.as_deref()?);
            return Some(Notice {
                step: t.step.clone(),
                status: t.to.as_str(),
                reason: t.reason.map(Reason::as_str),
                action_required: t.action.as_ref(),
                verdict: t.verdict.as_deref(),
                also: t.also.as_deref(),
                summary: t.summary.as_deref(),
                diagnostics: t.diagnostics.as_ref(),
                transition: Some((t.from, t.to)),
                ..base(event, event_id)
            });
        }
        let (record, event) = file
            .steps
            .iter()
            .find_map(|s| s.event.as_ref().filter(|e| e.seq == seq).map(|e| (s, e)))?;
        Some(Notice {
            step: step_dir_name(record.index, &record.name).ok(),
            status: "ok",
            ..base(EVENT_STEP_COMPLETED, &event.event_id)
        })
    }

    /// Record `step.completed` for the step at `index`, pending, in the same
    /// write as `change`. Returns its seq.
    pub fn step_event(
        &mut self,
        clock: &dyn Clock,
        index: u8,
        change: impl FnOnce(&mut RunFile),
    ) -> Result<u64> {
        let at = timestamp(clock.now());
        self.update(clock, |file| {
            change(file);
            file.seq += 1;
            let seq = file.seq;
            let event_id = event_id(&file.run_id, seq);
            if let Some(record) = file.steps.iter_mut().find(|s| s.index == index) {
                record.event = Some(StepEvent {
                    seq,
                    at,
                    event_id,
                    notify: Notify::Pending,
                });
            }
            seq
        })
    }
}

/// A new run's first state: `running`, created by transition 1, which sends
/// nothing.
/// Write the cancel marker file so a live runner converts SIGTERM into
/// `RunState::Canceled` rather than `RunState::Parked` (`interrupted`).
pub fn write_cancel_marker(layout: &Layout) -> Result<()> {
    directory(&layout.flow())?;
    write_atomic(
        &layout.cancel_marker(),
        b"1
",
        false,
    )
    .map_err(io_error)
}

/// Whether `flow cancel` has requested cancellation for this run.
pub fn is_cancel_requested(layout: &Layout) -> bool {
    layout.cancel_marker().is_file()
}

#[cfg(test)]
pub(crate) fn new_run_file(
    run_id: RunId,
    flow: String,
    at: SystemTime,
    day_anchor: LocalDate,
    first_step: String,
) -> RunFile {
    new_run_file_in_state(run_id, flow, at, day_anchor, first_step, RunState::Running)
}

pub(crate) fn new_run_file_in_state(
    run_id: RunId,
    flow: String,
    at: SystemTime,
    day_anchor: LocalDate,
    first_step: String,
    initial_state: RunState,
) -> RunFile {
    let at = timestamp(at);
    RunFile {
        schema_version: SCHEMA_VERSION,
        run_id,
        state: initial_state,
        flow,
        seq: 1,
        created: at,
        updated: at,
        day_anchor,
        session: None,
        ticket: None,
        cursor: Cursor {
            step: 1,
            name: first_step,
            attempt: 1,
            phase: Phase::Pending,
            pgid: None,
            review_round: None,
        },
        steps: Vec::new(),
        vars: BTreeMap::new(),
        verdict: None,
        evidence: None,
        skip: BTreeSet::new(),
        locks: Vec::new(),
        wait: None,
        prewait: None,
        queue: None,
        transitions: vec![Transition {
            seq: 1,
            from: None,
            to: initial_state,
            reason: None,
            at,
            step: None,
            event: None,
            event_id: None,
            notify: None,
            summary: None,
            diagnostics: None,
            action: None,
            verdict: None,
            also: None,
        }],
    }
}

/// Create a `0700` directory whose parent exists, or accept one that is
/// already there. Never follows a symlink: an existing entry must be a real
/// directory.
pub(crate) fn directory(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(DIR_MODE).create(path) {
        Ok(()) => {
            // A restrictive umask may clear even owner bits.
            return fs::set_permissions(path, Permissions::from_mode(DIR_MODE)).map_err(io_error);
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_error(e)),
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(StrataError::new(
            Code::InvalidInput,
            "expected a handoff directory, not a link or file",
        )
        .with_detail(json!({"reason": "handoff_path"}))),
        Err(e) => Err(io_error(e)),
    }
}

// Like strata-handoff's private writer: a fixed mode, and the directory is
// synced after the rename. `exclusive` refuses to replace an existing file.
fn write_atomic(path: &Path, bytes: &[u8], exclusive: bool) -> io::Result<()> {
    let dir = path.parent().expect("run.json has a parent");
    let name = path
        .file_name()
        .expect("run.json has a name")
        .to_string_lossy();
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let result = (|| {
        file.set_permissions(Permissions::from_mode(FILE_MODE))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if exclusive {
            rename_exclusive(&tmp, path)
        } else {
            fs::rename(&tmp, path)
        }
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    directory.sync_all()
}

/// `rename` that fails with `AlreadyExists` instead of replacing `to`.
/// Renames the directory entry itself, even a symlink.
pub(crate) fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    let c = |p: &Path| {
        CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(ErrorKind::InvalidInput))
    };
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: both are NUL-terminated strings that outlive the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
