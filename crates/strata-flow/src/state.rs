//! The run state machine (§1.4): the states, the closed list of reasons,
//! and which transitions exist. Every transition is recorded in `run.json`
//! before its webhook event is sent; see [`crate::run`].

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{Code, StrataError};

use crate::Result;

pub const EVENT_WAITING_HUMAN: &str = "flow.waiting_human";
pub const EVENT_FAILED: &str = "flow.failed";
pub const EVENT_PARKED: &str = "flow.parked";
pub const EVENT_COMPLETED: &str = "flow.completed";
/// Sent after a `"milestone": true` step completes. Not a transition.
pub const EVENT_STEP_COMPLETED: &str = "step.completed";
/// Carried along by a review loop's stop (§4.8): a review verdict of
/// `blocked`, or exhausted rounds. Only hooks that subscribe to it and get
/// no `flow.*` event for the same transition receive it (§1.4).
pub const EVENT_REVIEW_BLOCKED: &str = "review.blocked";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    WaitingHuman,
    Parked,
    Completed,
    Failed,
    Canceled,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingHuman => "waiting_human",
            Self::Parked => "parked",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    /// `completed`, `failed` and `canceled` are final.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }

    /// `waiting_human` and `parked` wait for `flow resume`.
    pub fn is_stopped(self) -> bool {
        matches!(self, Self::WaitingHuman | Self::Parked)
    }

    /// The webhook event a transition into this state sends. Entering
    /// `queued`, `running` or `canceled` sends none.
    pub fn event(self) -> Option<&'static str> {
        match self {
            Self::Queued | Self::Running | Self::Canceled => None,
            Self::WaitingHuman => Some(EVENT_WAITING_HUMAN),
            Self::Parked => Some(EVENT_PARKED),
            Self::Completed => Some(EVENT_COMPLETED),
            Self::Failed => Some(EVENT_FAILED),
        }
    }
}

/// The `reason` column of §1.4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    StepFailed,
    EngineError,
    CorruptState,
    Aborted,
    NotTty,
    NotConfirmed,
    ConfirmUnavailable,
    DepsPending,
    ReviewBlocked,
    StepBlocked,
    OutcomeUnknown,
    StepInterrupted,
    CutoffPassed,
    CutoffDayRolled,
    ReviewRoundsExhausted,
    LockUnavailable,
    LockLost,
    Interrupted,
    CutoffWhileQueued,
    Canceled,
    WaitUntilTimeout,
}

impl Reason {
    pub const ALL: &'static [Self] = &[
        Self::StepFailed,
        Self::EngineError,
        Self::CorruptState,
        Self::Aborted,
        Self::NotTty,
        Self::NotConfirmed,
        Self::ConfirmUnavailable,
        Self::DepsPending,
        Self::ReviewBlocked,
        Self::StepBlocked,
        Self::OutcomeUnknown,
        Self::StepInterrupted,
        Self::CutoffPassed,
        Self::CutoffDayRolled,
        Self::ReviewRoundsExhausted,
        Self::LockUnavailable,
        Self::LockLost,
        Self::Interrupted,
        Self::CutoffWhileQueued,
        Self::Canceled,
        Self::WaitUntilTimeout,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StepFailed => "step_failed",
            Self::EngineError => "engine_error",
            Self::CorruptState => "corrupt_state",
            Self::Aborted => "aborted",
            Self::NotTty => "not_tty",
            Self::NotConfirmed => "not_confirmed",
            Self::ConfirmUnavailable => "confirm_unavailable",
            Self::DepsPending => "deps_pending",
            Self::ReviewBlocked => "review_blocked",
            Self::StepBlocked => "step_blocked",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::StepInterrupted => "step_interrupted",
            Self::CutoffPassed => "cutoff_passed",
            Self::CutoffDayRolled => "cutoff_day_rolled",
            Self::ReviewRoundsExhausted => "review_rounds_exhausted",
            Self::LockUnavailable => "lock_unavailable",
            Self::LockLost => "lock_lost",
            Self::Interrupted => "interrupted",
            Self::CutoffWhileQueued => "cutoff_while_queued",
            Self::Canceled => "canceled",
            Self::WaitUntilTimeout => "wait_until_timeout",
        }
    }

    /// Whether a run waiting for this reason may only be resumed with an
    /// explicit `--rerun` or `--skip` (§4.11, §4.12): the step's outcome is
    /// unknown, so repeating it is the human's decision.
    pub fn needs_choice(self) -> bool {
        matches!(self, Self::OutcomeUnknown | Self::StepInterrupted)
    }

    pub fn is_cutoff(self) -> bool {
        matches!(
            self,
            Self::CutoffPassed | Self::CutoffDayRolled | Self::CutoffWhileQueued
        )
    }
}

/// Check one transition against the table in §1.4 and return the event it
/// sends. `from` is `None` for a new run. Anything else is `InvalidInput`
/// with reason `flow_transition`: a caller asked for a move the design does
/// not have.
pub fn check_transition(
    from: Option<RunState>,
    to: RunState,
    reason: Option<Reason>,
) -> Result<Option<&'static str>> {
    use Reason::*;
    use RunState::*;
    let allowed = match (from, to) {
        (None, Running | Queued) => reason.is_none(),
        (Some(Queued), Running) => reason.is_none(),
        (Some(Queued), Parked) => matches!(
            reason,
            Some(
                CutoffWhileQueued | CutoffPassed | CutoffDayRolled | LockUnavailable | Interrupted
            )
        ),
        (Some(Queued), Failed) => matches!(reason, Some(EngineError | CorruptState)),
        (Some(Queued | Running | WaitingHuman | Parked), RunState::Canceled) => {
            reason == Some(Reason::Canceled)
        }
        (Some(Running), Completed) => reason.is_none(),
        (Some(Running), Failed) => matches!(reason, Some(StepFailed | EngineError | CorruptState)),
        (Some(Running), WaitingHuman) => matches!(
            reason,
            Some(
                NotTty
                    | NotConfirmed
                    | ConfirmUnavailable
                    | DepsPending
                    | ReviewBlocked
                    | StepBlocked
                    | OutcomeUnknown
                    | StepInterrupted
            )
        ),
        (Some(Running), Parked) => matches!(
            reason,
            Some(
                CutoffPassed
                    | CutoffDayRolled
                    | StepFailed
                    | ReviewRoundsExhausted
                    | LockUnavailable
                    | LockLost
                    | Interrupted
                    | WaitUntilTimeout
            )
        ),
        // `flow resume`; a `--queue` run waits its turn again first.
        (Some(WaitingHuman | Parked), Running | Queued) => reason.is_none(),
        (Some(WaitingHuman | Parked), Failed) => reason == Some(Aborted),
        _ => false,
    };
    if !allowed {
        return Err(StrataError::new(
            Code::InvalidInput,
            "the flow run cannot make this transition",
        )
        .with_detail(json!({
            "reason": "flow_transition",
            "from": from.map(RunState::as_str),
            "to": to.as_str(),
            "cause": reason.map(Reason::as_str),
        })));
    }
    Ok(to.event())
}
