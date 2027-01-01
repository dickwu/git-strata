//! Envelope recognition and the human-gate mapping (§4.11), and the order in
//! which one attempt's result is judged (§4.7).
//!
//! The engine never takes part in a confirmation. A gated `git-strata`
//! command in a flow has stdin on `/dev/null`, so it is refused, and the
//! engine recognizes the refusal from the command's envelope and stops. The
//! exit status (0 or 1) cannot tell causes apart, so the decision rests on
//! `error.code`, then `error.detail.reason`; `message` is never parsed.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use strata_types::{Code, StrataError};

use crate::Reason;
use crate::exec::{Failure, Outcome};

/// One `{"ok","data","error"}` line from a child.
#[derive(Clone, PartialEq)]
pub struct Envelope {
    pub ok: bool,
    pub data: Value,
    pub error: Option<EnvelopeError>,
}

// `data` may hold anything the child printed; show only its shape.
impl fmt::Debug for Envelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Envelope")
            .field("ok", &self.ok)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// The parts of `error` the engine branches on. `message` is dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvelopeError {
    /// `None` for a code this build does not know.
    pub code: Option<Code>,
    /// `detail.reason`, if it is a short snake_case word.
    pub reason: Option<String>,
    /// `detail.command`, the gated command's label such as `publish` or
    /// `deps approve`, if it is short printable text.
    pub command: Option<String>,
}

impl Envelope {
    /// `data.pending_proposals` is a non-empty array. Only a hint (§4.11):
    /// a `gate: "deps"` step decides whether to stop.
    pub fn pending_proposals(&self) -> bool {
        self.data
            .get("pending_proposals")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())
    }
}

/// Parse the last non-empty line of `stdout_tail` as an envelope: an object
/// with exactly the keys `ok`, `data` and `error`, where `error` is `null`
/// when `ok` is true and an object with a string `code` and `message`
/// otherwise. Anything else is `None`. Values are never echoed.
pub fn parse_envelope(stdout_tail: &[u8]) -> Option<Envelope> {
    let line = stdout_tail
        .split(|&b| b == b'\n')
        .map(<[u8]>::trim_ascii)
        .rfind(|line| !line.is_empty())?;
    let Value::Object(mut fields) = serde_json::from_slice::<Value>(line).ok()? else {
        return None;
    };
    if fields.len() != 3 {
        return None;
    }
    let ok = fields.remove("ok")?.as_bool()?;
    let data = fields.remove("data")?;
    let error = fields.remove("error")?;
    let error = match (ok, error) {
        (true, Value::Null) => None,
        (false, Value::Object(error)) => {
            let code = error.get("code")?.as_str()?;
            error.get("message")?.as_str()?;
            let detail = error.get("detail");
            let text = |key: &str| detail.and_then(|d| d.get(key)).and_then(Value::as_str);
            Some(EnvelopeError {
                code: serde_json::from_value(Value::String(code.to_owned())).ok(),
                reason: text("reason").filter(|r| snake_word(r)).map(str::to_owned),
                command: text("command").filter(|c| label(c)).map(str::to_owned),
            })
        }
        _ => return None,
    };
    Some(Envelope { ok, data, error })
}

fn snake_word(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn label(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
}

/// A failed step's error as recorded in `run.json`: the code and the
/// reason, never the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepError {
    pub code: String,
    pub reason: Option<String>,
    /// Local diagnostics from a strict publish check, never a child's envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<CheckFailure>,
}

/// Only these fields from the host's CheckFailed can enter the run record.
/// The command and output may contain private values. Keep both out of Debug
/// and transition summaries (including notifications).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFailure {
    pub command: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default, deserialize_with = "check_tail")]
    pub output_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_error: Option<String>,
}

// Older daemons capped bytes before lossy UTF-8 decoding. Enforce the
// 8 KiB limit again on the text that enters the local run record.
fn check_tail<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let mut text = String::deserialize(input)?;
    let start = text.ceil_char_boundary(text.len().saturating_sub(8 * 1024));
    text.drain(..start);
    Ok(text)
}

impl fmt::Debug for CheckFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckFailure")
            .field("exit_code", &self.exit_code)
            .finish_non_exhaustive()
    }
}

impl StepError {
    fn of(error: &EnvelopeError) -> Self {
        Self {
            code: error.code.map_or("unrecognized", Code::as_str).to_owned(),
            reason: error.reason.clone(),
            detail: None,
        }
    }

    /// An error of the engine's own (a template that does not render, a
    /// repo that cannot be resolved): its code and `detail.reason`.
    pub fn of_error(error: &StrataError) -> Self {
        Self {
            code: error.code.as_str().to_owned(),
            reason: error
                .detail
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .filter(|r| snake_word(r))
                .map(str::to_owned),
            detail: None,
        }
    }
}

/// A gate the run waits on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HumanGate {
    /// `not_tty`, `not_confirmed`, `confirm_unavailable` or `outcome_unknown`.
    pub reason: Reason,
    /// The gated command's label from `detail.command`, or `inspect` for an
    /// unknown outcome.
    pub gate: Option<String>,
    /// `detail.reason`, for `not_confirmed` and `confirm_unavailable`.
    pub sub_reason: Option<String>,
}

/// One attempt, judged. The verdict file is the caller's: it reads it only
/// after [`Judged::Exited`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judged {
    /// The runner was told to stop.
    Interrupted,
    /// Wait for a human. Never retried.
    Human(HumanGate),
    /// `NotConfirmed` / `plan_changed`: nothing was tried or written, so the
    /// step is rerun once at once.
    PlanChanged,
    /// `Corrupt`: the run fails, whatever the policy.
    Corrupt(StepError),
    /// A failure for the error policy. `reason` is snake_case.
    Failed {
        reason: &'static str,
        error: Option<StepError>,
    },
    /// Exit status 0 with no failing envelope, or `NoCommit` on the rerun
    /// after a human gate.
    Exited { no_commit: bool },
}

/// Judge one attempt in the order of §4.7: the human gates of §4.11 first,
/// then a timeout, then the exit status. Two exceptions come before even
/// the gates: an interrupt, because the runner is stopping, and, after
/// that, `Unknown` and `Corrupt`, which no policy may retry.
///
/// `envelope_required` is set for argv steps whose `command` is
/// `git-strata`; without an envelope they fail with `envelope_missing`.
/// `after_human` is set on the rerun of a step that stopped at a human
/// gate, where `NoCommit` means the human already did the work.
pub fn judge(
    outcome: &Outcome,
    envelope: Option<&Envelope>,
    envelope_required: bool,
    after_human: bool,
) -> Judged {
    if outcome.failure == Some(Failure::Interrupted) {
        return Judged::Interrupted;
    }
    let error = envelope.and_then(|e| e.error.as_ref());
    if let Some(error) = error {
        let reason = error.reason.as_deref();
        let human = |reason, gate: Option<&str>, sub_reason: Option<&str>| {
            Judged::Human(HumanGate {
                reason,
                gate: gate.map(str::to_owned),
                sub_reason: sub_reason.map(str::to_owned),
            })
        };
        match error.code {
            Some(Code::NotTty) => return human(Reason::NotTty, error.command.as_deref(), None),
            Some(Code::NotConfirmed) if reason == Some("plan_changed") => {
                return Judged::PlanChanged;
            }
            Some(Code::NotConfirmed) => {
                return human(Reason::NotConfirmed, error.command.as_deref(), reason);
            }
            Some(Code::Unsupported)
                if matches!(
                    reason,
                    Some("not_interactive" | "passcode_not_set" | "cannot_evaluate")
                ) =>
            {
                return human(Reason::ConfirmUnavailable, error.command.as_deref(), reason);
            }
            Some(Code::Unknown) => return human(Reason::OutcomeUnknown, Some("inspect"), None),
            Some(Code::Corrupt) => return Judged::Corrupt(StepError::of(error)),
            Some(Code::NoCommit) if after_human => return Judged::Exited { no_commit: true },
            _ => {}
        }
    }
    let step_error = error.map(StepError::of);
    if let Some(failure) = &outcome.failure {
        return Judged::Failed {
            reason: failure.reason(),
            error: step_error,
        };
    }
    match envelope {
        None if envelope_required => Judged::Failed {
            reason: "envelope_missing",
            error: None,
        },
        Some(envelope) if !envelope.ok => Judged::Failed {
            reason: "step_error",
            error: step_error,
        },
        _ => Judged::Exited { no_commit: false },
    }
}
