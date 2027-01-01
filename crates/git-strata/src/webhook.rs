//! Outbound webhooks. Only the daemon selects destinations, reads credentials,
//! builds the clipped body and signs it. CLI file inputs are explicit and local.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;

use serde::Deserialize;
use serde_json::{Value, json};
use strata_handoff::{EVIDENCE_SCHEMA, HandoffFile, ReviewVerdict};
use strata_types::{Code, RunId, StrataError};

use crate::Result;
use crate::args::{WebhookCmd, WebhookEmitArgs};
use crate::cmds::invalid;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;

pub(crate) fn run(ctx: &Ctx, cmd: WebhookCmd) -> Result<Envelope> {
    crate::agent::require_feature(&ctx.paths.socket, "webhook.emit")?;
    match cmd {
        WebhookCmd::Emit(args) => emit(ctx, *args),
        WebhookCmd::Test { name } => test(ctx, &name),
    }
}

fn test(ctx: &Ctx, name: &str) -> Result<Envelope> {
    match ctx.call("webhook_test", json!({"name": name}), Kind::Write) {
        Ok(data) => Ok(Envelope::ok(data)),
        Err(error) => {
            // The RPC client retains only StrataError on failure.
            match error
                .detail
                .as_ref()
                .and_then(|d| d.get("diagnostic"))
                .cloned()
            {
                Some(diagnostic) => Ok(Envelope::err_with(error, diagnostic)),
                None => Err(error),
            }
        }
    }
}

fn emit(ctx: &Ctx, mut args: WebhookEmitArgs) -> Result<Envelope> {
    let handoff_manifest = if let Some(id) = &args.run_id {
        let id = RunId::try_from(id.clone()).map_err(|e| invalid("webhook_run_id", e.message))?;
        // TOML diagnostics can quote credentials or URLs from the local config.
        let config = ctx.config().map_err(|e| {
            StrataError::new(e.code, "cannot load local config for --run")
                .with_detail(json!({"reason": "config_unreadable"}))
        })?;
        let run = crate::handoff::existing_run(&config.paths.root, id)?;
        let manifest = run.read_manifest()?;
        args.flow = args.flow.or(manifest.flow);
        args.session = args.session.or_else(|| manifest.session.map(String::from));
        args.ticket = args.ticket.or(manifest.ticket);
        Some(run.manifest())
    } else {
        None
    };
    let summary = match args.summary_file {
        Some(path) => {
            let bytes = read_file(
                &path,
                64 * 1024,
                "webhook_summary_file",
                "webhook_summary_size",
            )?;
            Some(
                String::from_utf8(bytes)
                    .map_err(|_| invalid("webhook_summary_file", "expected a UTF-8 summary"))?,
            )
        }
        None => args.summary,
    };
    let verdict = args
        .verdict_file
        .as_deref()
        .map(|path| verdict(path, args.run_id.as_deref()))
        .transpose()?;
    let action = (args.gate.is_some() || args.action.is_some() || args.resume.is_some()).then(
        || json!({"gate": args.gate, "command": args.action, "resume": args.resume, "see": null}),
    );
    let mut params = json!({
        "event": args.event, "hooks": args.hooks, "event_id": args.event_id,
        "run_id": args.run_id, "flow": args.flow, "session": args.session,
        "ticket": args.ticket, "step": args.step, "status": args.status,
        "reason": args.reason, "action_required": action, "verdict": verdict,
        "handoff_manifest": handoff_manifest,
        "summary": summary, "sync": args.sync, "dry_run": args.dry_run,
    });
    mask_stop_text(&args.event, &mut params);
    let data = ctx.call("webhook_emit", params, Kind::Write)?;
    // Previews and events with no subscribers also have empty deliveries.
    // A config error while checking for this notice must not fail a successful RPC.
    if data["deliveries"].as_array().is_some_and(Vec::is_empty)
        && ctx.config().is_ok_and(|config| config.webhooks.is_empty())
    {
        eprintln!("note: no webhooks configured");
    }
    Ok(Envelope::ok(data))
}

// These display fields predate diagnostics. A legacy daemon receives them
// even if the optional parameter is omitted or refused before dispatch.
pub(crate) fn mask_stop_text(event: &str, params: &mut Value) {
    if matches!(event, strata_flow::EVENT_PARKED | strata_flow::EVENT_FAILED) {
        for field in ["/reason", "/summary", "/verdict/summary"] {
            if let Some(Value::String(text)) = params.pointer_mut(field) {
                *text = strata_types::redact::diagnostic(text);
            }
        }
    }
}

// Refuse oversized files rather than silently sending a prefix. Bound the read
// on the opened file even if it grows; don't wait for a writer on a FIFO.
fn read_file(path: &str, limit: u64, reason: &str, size_reason: &str) -> Result<Vec<u8>> {
    let unreadable = || invalid(reason, "expected a readable regular file, not a symlink");
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => {
                StrataError::new(Code::NoSuchPath, "webhook input file not found")
                    .with_detail(json!({"reason": reason}))
            }
            _ => unreadable(),
        })?;
    let meta = file.metadata().map_err(|_| unreadable())?;
    if !meta.is_file() {
        return Err(unreadable());
    }
    if meta.len() > limit {
        return Err(
            StrataError::new(Code::TooLarge, "webhook input exceeds the byte limit")
                .with_detail(json!({"reason": size_reason, "limit": limit})),
        );
    }
    let mut bytes = vec![0; meta.len() as usize];
    file.read_exact(&mut bytes).map_err(|_| unreadable())?;
    if file.metadata().map_err(|_| unreadable())?.len() != meta.len() {
        return Err(invalid(reason, "webhook input changed size while reading"));
    }
    Ok(bytes)
}

// Recognize v1 metadata without forwarding it or following any paths in the document.
#[derive(Deserialize)]
struct Version {
    schema_version: u64,
}

#[derive(Deserialize)]
struct Verdict {
    kind: String,
    status: String,
    round: Option<u32>,
    scope: Option<String>,
    blocking: Option<u64>,
    summary: Option<String>,
    #[serde(flatten)]
    metadata: std::collections::BTreeMap<String, Value>,
}

pub(crate) fn verdict(path: &str, run_id: Option<&str>) -> Result<Value> {
    let bytes = read_file(path, 2048, "webhook_verdict_file", "verdict_size")?;
    // Never echo serde errors: they may quote arbitrary file contents.
    let schema = || invalid("verdict_schema", "expected a step or review verdict");
    // Check the version before assuming even the presence of the v1 keys.
    let version: Version = serde_json::from_slice(&bytes).map_err(|_| schema())?;
    if version.schema_version == EVIDENCE_SCHEMA {
        // Use the full codec here. Only the existing projection crosses the wire.
        let v = ReviewVerdict::decode(&bytes)?;
        if run_id.is_some_and(|id| id != v.run_id.as_str()) {
            return Err(schema());
        }
        return Ok(json!({
            "kind": v.kind, "status": v.status, "round": v.round, "scope": v.scope,
            "blocking": v.blocking, "summary": v.summary, "path": path,
        }));
    }
    if version.schema_version > EVIDENCE_SCHEMA {
        return Err(
            StrataError::new(Code::Unsupported, "unsupported verdict version")
                .with_detail(json!({"reason": "handoff_schema"})),
        );
    }
    let v: Verdict = serde_json::from_slice(&bytes).map_err(|_| schema())?;
    let valid = match v.kind.as_str() {
        "step" => {
            matches!(v.status.as_str(), "ok" | "failed" | "blocked")
                && v.round.is_none()
                && v.scope.is_none()
                && v.blocking.is_none()
                && v.summary.as_ref().is_none_or(|s| s.len() <= 512)
        }
        "review" => {
            matches!(
                v.status.as_str(),
                "approved" | "changes_requested" | "blocked"
            ) && matches!(v.round, Some(1..=99))
                && v.blocking.is_some()
                && v.scope.as_ref().is_some_and(|s| {
                    (1..=32).contains(&s.len())
                        && s.as_bytes()[0].is_ascii_alphanumeric()
                        && s.bytes().all(|b| {
                            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                        })
                })
        }
        _ => false,
    };
    // Allow the documented v1 metadata for each kind, but never treat it as
    // event input. In particular the file cannot supply its own path.
    let metadata_ok = v
        .metadata
        .iter()
        .all(|(key, value)| match (v.kind.as_str(), key.as_str()) {
            (_, "schema_version") => true, // checked separately above
            (_, "run_id" | "created") | ("step", "output") | ("review", "findings") => {
                value.is_string()
            }
            ("step", "step") => value.is_object(),
            ("step", "artifacts") => value.as_array().is_some_and(|a| a.len() <= 8),
            ("step", "next") => value.is_null() || value.is_string(),
            ("review", "non_blocking") => value.is_u64(),
            _ => false,
        });
    if version.schema_version != 1 || !valid || !metadata_ok {
        return Err(schema());
    }
    if let (Some(id), Some(file_id)) = (run_id, v.metadata.get("run_id"))
        && file_id != id
    {
        return Err(invalid(
            "verdict_schema",
            "verdict run_id does not match --run",
        ));
    }
    Ok(json!({
        "kind":v.kind, "status":v.status, "round":v.round, "scope":v.scope,
        "blocking":v.blocking, "summary":v.summary, "path":path,
    }))
}
