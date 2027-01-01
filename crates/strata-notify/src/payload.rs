use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{
    Code, FlowDiagnostics, SessionId, StrataError, WEBHOOK_EVENT_TEST,
    is_subscribable_webhook_event, redact, serde_rfc3339,
};

use crate::text::{clean, clip};

const MAX_BODY: usize = 4095;
const SUMMARY_BUDGET: usize = 1024;

/// Input to a single emission. The caller supplies the clock and event ID and
/// checks the manifest against its configured handoff root. No I/O in `build`.
pub struct EventFields {
    pub event: String,
    pub event_id: String,
    pub timestamp: SystemTime,
    pub run_id: Option<String>,
    pub flow: Option<String>,
    pub session: Option<SessionId>,
    pub ticket: Option<String>,
    pub step: Option<String>,
    pub status: Option<String>,
    pub reason: Option<String>,
    pub action_required: Option<ActionRequired>,
    pub verdict: Option<VerdictBrief>,
    pub handoff_manifest: Option<String>,
    pub summary: Option<String>,
    /// Optional projection of a flow.parked or flow.failed transition.
    pub diagnostics: Option<FlowDiagnostics>,
    /// Proposal lifecycle events only; absent from every other body.
    pub proposal: Option<ProposalNotice>,
}

/// Proposal fields appended to the proposal lifecycle event bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalNotice {
    pub proposal_id: u64,
    pub repo: String,
    pub state: String,
    /// Effective sync.deps policy of the repo: apply or confirm.
    pub mode: String,
    pub origin_session: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequired {
    pub gate: Option<String>,
    pub command: Option<String>,
    pub resume: Option<String>,
    pub see: Option<String>,
}

/// Projection only: no artifacts, findings or other handoff content.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerdictBrief {
    pub kind: String,
    pub status: String,
    pub round: Option<u32>,
    pub scope: Option<String>,
    pub blocking: Option<u64>,
    pub summary: Option<String>,
    pub path: String,
}

pub struct Body {
    /// Use these exact bytes for both signing and delivery.
    pub json: String,
    pub clipped: Vec<&'static str>,
}

// Keep the v1 base fields in wire order. Event-specific fields are additive.
#[derive(Serialize)]
struct Payload<'a> {
    schema_version: u8,
    event: &'a str,
    event_id: &'a str,
    #[serde(with = "serde_rfc3339")]
    timestamp: SystemTime,
    run_id: Option<&'a str>,
    flow: Option<&'a str>,
    session: Option<&'a SessionId>,
    ticket: Option<String>,
    step: Option<&'a str>,
    status: Option<&'a str>,
    reason: Option<String>,
    action_required: Option<ActionRequired>,
    verdict: Option<Verdict>,
    handoff_manifest: Option<&'a str>,
    summary: Option<String>,
    #[serde(flatten)]
    proposal: Option<ProposalPayload<'a>>,
    #[serde(flatten)]
    diagnostics: Option<FlowDiagnostics>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    truncated: Vec<&'static str>,
}

#[derive(Serialize)]
struct ProposalPayload<'a> {
    proposal_id: u64,
    repo: &'a str,
    state: &'a str,
    mode: &'a str,
    origin_session: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Verdict {
    Full(VerdictBrief),
    Reduced {
        kind: String,
        status: String,
        path: String,
    },
}

/// Produce a compact, size-bounded body. Clipping never mutates the input.
pub fn build(fields: &EventFields) -> Result<Body, StrataError> {
    validate(fields)?;
    let seconds = fields
        .timestamp
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| invalid("webhook_timestamp"))?
        .as_secs();
    let mut payload = Payload {
        schema_version: 1,
        event: &fields.event,
        event_id: &fields.event_id,
        timestamp: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
        run_id: fields.run_id.as_deref(),
        flow: fields.flow.as_deref(),
        session: fields.session.as_ref(),
        ticket: fields.ticket.clone(),
        step: fields.step.as_deref(),
        status: fields.status.as_deref(),
        reason: fields.reason.clone(),
        action_required: fields.action_required.clone(),
        verdict: fields.verdict.clone().map(Verdict::Full),
        handoff_manifest: fields.handoff_manifest.as_deref(),
        summary: fields.summary.clone(),
        diagnostics: fields
            .diagnostics
            .as_ref()
            .filter(|_| matches!(fields.event.as_str(), "flow.parked" | "flow.failed"))
            .cloned(),
        proposal: fields.proposal.as_ref().map(|p| ProposalPayload {
            proposal_id: p.proposal_id,
            repo: &p.repo,
            state: &p.state,
            mode: &p.mode,
            origin_session: p.origin_session.as_deref(),
        }),
        truncated: Vec::new(),
    };
    payload.apply_budgets()?;
    let mut budget = SUMMARY_BUDGET;
    loop {
        // Include the actual JSON escapes and the truncated list at every step.
        let json = serde_json::to_string(&payload).map_err(|_| defect())?;
        if json.len() <= MAX_BODY {
            // A String is UTF-8 by construction. Also require a JSON round trip.
            serde_json::from_str::<serde_json::Value>(&json).map_err(|_| defect())?;
            return Ok(Body {
                json,
                clipped: payload.truncated,
            });
        }
        if !payload.shrink(&mut budget) {
            return Err(defect());
        }
    }
}

impl Payload<'_> {
    fn apply_budgets(&mut self) -> Result<(), StrataError> {
        let stopped = matches!(self.event, "flow.parked" | "flow.failed");
        let display = |text: &str| {
            if stopped {
                // Mask individual lines before joining them, then check the
                // final text in case cleanup brought a label and value together.
                redact::diagnostic(&clean(&redact::diagnostic(text)))
            } else {
                clean(text)
            }
        };
        self.summary = self.summary.as_deref().map(display);
        self.reason = self.reason.as_deref().map(display);
        if let Some(d) = &mut self.diagnostics {
            // A token can also be a syntactically valid snake_case word.
            if d.step_reason.as_deref().is_some_and(redact::private_value) {
                d.step_reason = None;
            }
            if let Some(error) = &mut d.error {
                if error.reason.as_deref().is_some_and(redact::private_value) {
                    error.reason = None;
                }
                error.message = error.message.as_deref().map(display);
                if clip(&mut error.message, 1024) {
                    self.truncated.push("error.message");
                }
            }
            if d.changed_paths.len() > 20
                || d.changed_path_count
                    .is_some_and(|n| n > d.changed_paths.len())
            {
                d.changed_paths.truncate(20);
                self.truncated.push("changed_paths");
            }
            for path in &mut d.changed_paths {
                *path = redact::path(&clean(&redact::path(path)));
            }
            if let Some(path) = &d.log_path {
                let expected = self
                    .handoff_manifest
                    .zip(self.step)
                    .and_then(|(manifest, step)| {
                        Some(
                            Path::new(manifest)
                                .parent()?
                                .join("steps")
                                .join(step)
                                .join("run.log"),
                        )
                    });
                if expected.as_deref() != Some(Path::new(path))
                    || over_escaped_limit(Some(path), 1100)?
                {
                    d.log_path = None;
                    self.truncated.push("log_path");
                }
            }
        }
        if clip(&mut self.summary, SUMMARY_BUDGET) {
            self.truncated.push("summary");
        }
        if clip(&mut self.reason, 256) {
            self.truncated.push("reason");
        }
        if let Some(Verdict::Full(v)) = &mut self.verdict {
            v.summary = v.summary.as_deref().map(display);
            if clip(&mut v.summary, 256) {
                self.truncated.push("verdict.summary");
            }
        }
        if clip(&mut self.ticket, 128) {
            self.truncated.push("ticket");
        }

        if let Some(action) = &mut self.action_required {
            for (name, field) in [
                ("action_required.command", &mut action.command),
                ("action_required.resume", &mut action.resume),
            ] {
                if over_escaped_limit(field.as_deref(), 768)? {
                    *field = None;
                    self.truncated.push(name);
                    // Script events without a run have no status command to offer.
                    action.see = self.run_id.map(|id| format!("git-strata flow status {id}"));
                }
            }
        }
        if over_escaped_limit(self.handoff_manifest, 1100)? {
            self.handoff_manifest = None;
            self.truncated.push("handoff_manifest");
        }
        Ok(())
    }

    // Make exactly one effective change, skipping absent or already-small fields.
    fn shrink(&mut self, budget: &mut usize) -> bool {
        let name = if let Some(d) = &mut self.diagnostics
            && d.changed_paths.len() > 1
        {
            d.changed_paths.pop();
            "changed_paths"
        } else if self.summary.is_some() {
            loop {
                *budget /= 2;
                if clip(&mut self.summary, *budget) {
                    break "summary";
                }
            }
        } else if let Some(Verdict::Full(v)) = &mut self.verdict {
            self.verdict = Some(Verdict::Reduced {
                kind: std::mem::take(&mut v.kind),
                status: std::mem::take(&mut v.status),
                path: std::mem::take(&mut v.path),
            });
            "verdict"
        } else if clip(&mut self.reason, 64) {
            "reason"
        } else if self.verdict.take().is_some() {
            "verdict"
        } else if self.ticket.take().is_some() {
            "ticket"
        } else if let Some(d) = &mut self.diagnostics {
            if d.log_path.take().is_some() {
                "log_path"
            } else if d.changed_paths.pop().is_some() {
                "changed_paths"
            } else if let Some(error) = &mut d.error
                && let Some(message) = &error.message
            {
                let half = message.len() / 2;
                clip(&mut error.message, if half < 3 { 0 } else { half });
                "error.message"
            } else {
                return false;
            }
        } else {
            return false;
        };
        if !self.truncated.contains(&name) {
            self.truncated.push(name);
        }
        true
    }
}

fn over_escaped_limit(value: Option<&str>, limit: usize) -> Result<bool, StrataError> {
    let Some(value) = value else { return Ok(false) };
    // Count the escaped content, not the two JSON string delimiters.
    Ok(
        value.len() > limit
            || serde_json::to_string(value).map_err(|_| defect())?.len() > limit + 2,
    )
}

fn validate(f: &EventFields) -> Result<(), StrataError> {
    if f.event != WEBHOOK_EVENT_TEST && !is_subscribable_webhook_event(&f.event) {
        return Err(invalid("webhook_event"));
    }
    if !(8..=64).contains(&f.event_id.len())
        || !f
            .event_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(invalid("webhook_event_id"));
    }
    // Until RunId is a shared type, check before interpolating into `see`.
    if let Some(id) = &f.run_id
        && !id.strip_prefix("r-").is_some_and(|s| {
            s.len() == 10
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || matches!(b, b'2'..=b'7'))
        })
    {
        return Err(invalid("webhook_run_id"));
    }
    if f.flow.as_deref().is_some_and(|s| !valid_name(s)) {
        return Err(invalid("webhook_flow"));
    }
    if let Some(step) = &f.step
        && !step.split_once('-').is_some_and(|(n, name)| {
            n.len() == 2 && n != "00" && n.bytes().all(|b| b.is_ascii_digit()) && valid_name(name)
        })
    {
        return Err(invalid("webhook_step"));
    }
    let reason = |s: &str| {
        (1..=64).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    if let Some(d) = &f.diagnostics
        && (d.step_reason.as_deref().is_some_and(|s| !reason(s))
            || d.error.as_ref().is_some_and(|e| {
                e.reason.as_deref().is_some_and(|s| !reason(s))
                    || (e.code != "unrecognized" && !Code::ALL.iter().any(|c| c.as_str() == e.code))
            }))
    {
        return Err(invalid("webhook_diagnostics"));
    }
    Ok(())
}

fn valid_name(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn invalid(reason: &'static str) -> StrataError {
    StrataError::new(Code::InvalidInput, "invalid webhook event fields")
        .with_detail(json!({"reason": reason}))
}

fn defect() -> StrataError {
    StrataError::new(
        Code::Corrupt,
        "could not construct a valid, size-bounded webhook body",
    )
    .with_detail(json!({"reason": "webhook_payload"}))
}
