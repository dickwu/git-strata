//! Envelope recognition and the human-gate mapping (§4.11), and the order in
//! which one attempt's result is judged (§4.7).
//!
//! The engine never takes part in a confirmation. A gated `git-strata`
//! command in a flow has stdin on `/dev/null`, so it is refused, and the
//! engine recognizes the refusal from the command's envelope and stops. The
//! exit status (0 or 1) cannot tell causes apart, so the decision rests on
//! `error.code`, then `error.detail.reason`; `message` is never parsed.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use strata_types::{Code, FlowError, StrataError, redact};

use crate::Reason;
use crate::exec::{Exit, Failure, Outcome};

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

/// The engine never branches on diagnostic text.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvelopeError {
    /// `None` for a code this build does not know.
    pub code: Option<Code>,
    /// `detail.reason`, if it is a short snake_case word.
    pub reason: Option<String>,
    /// `detail.command`, the gated command's label such as `publish` or
    /// `deps approve`, if it is short printable text.
    pub command: Option<String>,
    /// The legacy no-change publish or an explicitly equal push on resume.
    no_commit_after_human: bool,
    private_reason: bool,
    message: Message,
}

impl fmt::Debug for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvelopeError")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

/// Held only until the projection for a stopped attempt is made.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) enum Message {
    #[default]
    Absent,
    Text(String),
    Check(Box<CheckFailure>),
    /// Verification of an already delivered plan follows the ordinary step
    /// policy. Keep its diagnostic through retries without replacing the plan.
    Candidate(Box<strata_types::FlowDiagnostics>),
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<omitted>")
    }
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
            let message = error.get("message")?.as_str()?;
            let detail = error.get("detail");
            let text = |key: &str| detail.and_then(|d| d.get(key)).and_then(Value::as_str);
            let code = serde_json::from_value(Value::String(code.to_owned())).ok();
            let check = detail
                .filter(|_| code == Some(Code::CheckFailed))
                .and_then(|d| CheckFailure::deserialize(d).ok());
            Some(EnvelopeError {
                code,
                reason: text("reason").filter(|r| snake_word(r)).map(str::to_owned),
                command: text("command").filter(|c| label(c)).map(str::to_owned),
                no_commit_after_human: code == Some(Code::NoCommit) && no_change(detail, &data),
                private_reason: false,
                message: match check {
                    Some(c) => Message::Check(Box::new(c)),
                    None => Message::Text(message.to_owned()),
                },
            })
        }
        _ => return None,
    };
    Some(Envelope { ok, data, error })
}

// Legacy publishes can omit detail. Once a child supplies a diagnostic,
// require positive evidence: a nested flow_step_failed also has no branch
// or repo, but its outer NoCommit is still a failure.
fn no_change(detail: Option<&Value>, data: &Value) -> bool {
    // A multi-repo publish keeps the error of the repo that stopped it.
    // Its unchanged base says nothing about the other repos' deliveries.
    for report in detail.into_iter().chain([data]) {
        for (key, field) in [
            ("already_published", "push"),
            ("published_before", "push"),
            ("pushes", "outcome"),
        ] {
            if let Some(entries) = report[key].as_array()
                && entries.iter().any(|entry| {
                    let push = &entry[field];
                    !entry["stopped"].is_null() || (!push.is_null() && push["kind"] != "Pushed")
                })
            {
                return false;
            }
        }
    }
    let Some(d) = detail.filter(|v| !v.is_null()) else {
        return true;
    };
    if let Some(state) = d.get("state") {
        return state == "Equal" && d.get("reason").is_none();
    }
    if d.get("branch").is_some() {
        return false;
    }
    if let Some(reason) = d.get("reason") {
        return reason == "nothing_to_publish";
    }
    d.as_object().is_some_and(|fields| fields.is_empty())
        || d["base"]
            .as_str()
            .is_some_and(|base| strata_types::CommitOid::try_from(base.to_owned()).is_ok())
}

// Replace known values before clipping. A sentinel prevents one replacement
// from expanding another when a variable happens to match part of the marker.
fn mask<'a>(raw: &str, values: impl Iterator<Item = &'a String>) -> String {
    // Classify credentials before replacing literals. A rendered value
    // might itself match part of a flag such as --password.
    let mut text = redact::diagnostic(raw).replace("[redacted]", "\0");
    let mut values: Vec<_> = values.filter(|v| !v.is_empty()).collect();
    values.sort_unstable_by_key(|v| std::cmp::Reverse(v.len()));
    for value in values {
        let clean = crate::clean_text(value);
        if clean.is_empty() || !text.contains(&clean) {
            continue;
        }
        // A short switch such as CI=1 must not erase the digits of a
        // compiler error code. Still hide the literal as a separate word.
        if clean.len() < 4 && clean.bytes().all(|c| c.is_ascii_alphanumeric()) {
            let mut masked = String::new();
            let mut start = 0;
            for (at, _) in text.match_indices(&clean) {
                let end = at + clean.len();
                if !text[..at].ends_with(char::is_alphanumeric)
                    && !text[end..].starts_with(char::is_alphanumeric)
                {
                    masked.push_str(&text[start..at]);
                    masked.push('\0');
                    start = end;
                }
            }
            masked.push_str(&text[start..]);
            text = masked;
        } else {
            text = text.replace(&clean, "\0");
        }
    }
    text.replace('\0', "[redacted]")
}

pub(crate) fn private_values(
    env: &BTreeMap<String, String>,
) -> impl Iterator<Item = &String> + Clone {
    env.iter().filter_map(|(k, v)| {
        // These names already appear in the event, and a short step
        // name like "test" can otherwise hide the failing command.
        (!matches!(
            k.as_str(),
            "STRATA_FLOW_STEP"
                | "STRATA_FLOW_NAME"
                | "STRATA_SESSION"
                | "STRATA_REPO"
                | "STRATA_FLOW_RUN_ID"
                | "STRATA_FLOW_PLAN_ID"
        ))
        .then_some(v)
    })
}

/// Remove the rendered environment while it is still available. No child
/// data, arbitrary detail, or raw error text goes into a notification.
pub(crate) fn step_envelope(
    stdout: &[u8],
    env: &BTreeMap<String, String>,
    vars: &BTreeMap<String, String>,
) -> Option<Envelope> {
    let mut envelope = parse_envelope(stdout)?;
    if let Some(e) = &mut envelope.error {
        let values = private_values(env).chain(vars.values());
        // Keep the original reason for gate decisions. A child's snake_case
        // word is not necessarily safe to persist or put in a summary.
        e.private_reason = e.reason.as_ref().is_some_and(|r| {
            redact::private_value(r)
                || values
                    .clone()
                    .any(|v| v == r || (v.len() >= 4 && r.contains(v)))
        });
        match &mut e.message {
            Message::Text(text) => *text = mask(text, values),
            Message::Check(check) => check.mask_values(values),
            Message::Absent | Message::Candidate(_) => {}
        }
    }
    Some(envelope)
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
    #[serde(skip)]
    pub(crate) message: Message,
    /// Local diagnostics from a strict publish check, never a child's envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<CheckFailure>,
}

/// Only these fields from the host's CheckFailed can enter the run record.
/// The command and output may contain private values. Keep both out of Debug
/// and transition summaries. A notification gets only a redacted excerpt.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFailure {
    #[serde(deserialize_with = "check_command")]
    pub command: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default, deserialize_with = "check_tail")]
    pub output_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "spawn_error"
    )]
    pub spawn_error: Option<String>,
}

impl CheckFailure {
    pub(crate) fn mask_values<'a>(&mut self, values: impl Iterator<Item = &'a String> + Clone) {
        self.command = mask(&self.command, values.clone());
        if let Some(error) = &mut self.spawn_error {
            *error = mask(error, values.clone());
        }
        self.output_tail = redact::bound_check_output(mask(&self.output_tail, values));
    }
}

fn check_command<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    Ok(redact::check_command(&String::deserialize(input)?))
}

fn spawn_error<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(input)?
        .as_deref()
        .map(redact::diagnostic))
}

// Older daemons returned raw output and capped bytes before UTF-8 decoding.
// Redact first so clipping cannot remove a credential's label.
fn check_tail<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    Ok(redact::received_check_output(&String::deserialize(input)?))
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
            reason: error.reason.clone().filter(|_| !error.private_reason),
            message: error.message.clone(),
            detail: None,
        }
    }

    /// An error of the engine's own (a template that does not render, a
    /// repo that cannot be resolved): its code and `detail.reason`.
    pub fn of_error(error: &StrataError) -> Self {
        Self {
            code: error.code.as_str().to_owned(),
            message: Message::Text(error.message.clone()),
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

    pub(crate) fn check(&self) -> Option<&CheckFailure> {
        match &self.message {
            Message::Check(check) => Some(check),
            _ => self.detail.as_ref(),
        }
    }

    pub(crate) fn for_notice(&self, vars: &BTreeMap<String, String>) -> FlowError {
        let safe = |raw: &str| mask(raw, vars.values());
        let message = if let Some(check) = self.check() {
            let mut command = safe(&check.command);
            command.truncate(command.floor_char_boundary(384));
            let tail = safe(&check.output_tail);
            let start = tail.ceil_char_boundary(tail.len().saturating_sub(512));
            format!("Check `{command}` failed. {}", &tail[start..])
        } else if matches!(self.message, Message::Candidate(_)) {
            "The exported inputs of the delivered plan changed.".to_owned()
        } else if let Message::Text(text) = &self.message {
            let mut message = safe(text);
            message.truncate(message.floor_char_boundary(1024));
            message
        } else {
            String::new()
        };
        FlowError {
            code: self.code.clone(),
            reason: self.reason.clone(),
            message: (!message.is_empty()).then_some(message),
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
            Some(Code::NoCommit)
                if after_human
                    && error.no_commit_after_human
                    && matches!(outcome.failure, None | Some(Failure::Exit(Exit::Code(1)))) =>
            {
                return Judged::Exited { no_commit: true };
            }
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
