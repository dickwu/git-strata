//! Outbound webhook RPCs. Only a probe posts on the request thread. A
//! synchronous emit still uses the ordinary durable queue and delivery pass.

use std::os::unix::fs::MetadataExt;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_notify::{
    Disposition, EventFields, Outcome, PostResult, Secret, SecretSource, build, classify,
    load_secret,
};
use strata_types::{Code, SessionId, StrataError, WEBHOOK_EVENT_TEST, WebhookName};

use super::{
    Delivery, Emission, Job, Notifier, POLL, Source, endpoint, invalid, payload, post, subscribed,
};
use crate::Result;
use crate::rpc::WebhookEmitParams;
use crate::startup::Core;

const SYNC_WAIT: Duration = Duration::from_secs(11);

fn event_id() -> String {
    let mut bytes = [0u8; 26];
    // SAFETY: the entire buffer is writable for the supplied length.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    let mut id = String::from("evt-");
    for b in bytes {
        id.push(b"abcdefghijklmnopqrstuvwxyz234567"[usize::from(b & 31)] as char);
    }
    id
}

fn fields(p: &WebhookEmitParams, timestamp: SystemTime) -> Result<EventFields> {
    Ok(EventFields {
        event: p.event.clone(),
        event_id: p.event_id.clone().unwrap_or_else(event_id),
        timestamp,
        run_id: p.run_id.clone(),
        flow: p.flow.clone(),
        session: p
            .session
            .clone()
            .map(SessionId::try_from)
            .transpose()
            .map_err(|_| invalid("webhook_session"))?,
        ticket: p.ticket.clone(),
        step: p.step.clone(),
        status: p.status.clone(),
        reason: p.reason.clone(),
        action_required: p.action_required.clone(),
        verdict: p.verdict.clone(),
        handoff_manifest: p.handoff_manifest.clone(),
        summary: p.summary.clone(),
        diagnostics: p.diagnostics.clone(),
        proposal: None,
    })
}

// Only newly queued jobs retain senders. One deadline for the entire
// fan-out, independent of wall clock changes and the retry schedule.
pub(super) fn wait_first(
    deliveries: &mut [Delivery],
    rx: mpsc::Receiver<Delivery>,
    deadline: Instant,
    stop: impl Fn() -> bool,
) {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // At shutdown or timeout still collect results already in the channel.
        let wait = if stop() {
            Duration::ZERO
        } else {
            remaining.min(POLL)
        };
        match rx.recv_timeout(wait) {
            Ok(result) => {
                if let Some(d) = deliveries.iter_mut().find(|d| d.hook == result.hook) {
                    *d = result;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) if !wait.is_zero() => continue,
            Err(_) => break,
        }
    }
}

pub(crate) fn webhook_emit(
    core: &Core,
    p: &WebhookEmitParams,
    stop: &dyn Fn() -> bool,
) -> Result<Value> {
    let config = &core.snapshot()?.config;
    let notify = &core.notify;
    let fields = fields(p, notify.now())?;
    let Emission { body, deliveries } = if p.dry_run {
        Emission {
            body: payload(config, &fields, &p.hooks)?,
            deliveries: Vec::new(),
        }
    } else if p.sync {
        let (tx, rx) = mpsc::channel();
        let mut emission = notify.enqueue(config, Source::Rpc, &fields, &p.hooks, Some(&tx))?;
        drop(tx);
        wait_first(
            &mut emission.deliveries,
            rx,
            Instant::now() + SYNC_WAIT,
            || stop() || core.locks.is_shut_down() || core.drain.drain_requested(),
        );
        emission
    } else {
        notify.emit(config, Source::Rpc, &fields, &p.hooks)?
    };
    let mut data = json!({
        "event_id": fields.event_id, "bytes": body.json.len(),
        "clipped": body.clipped, "deliveries": deliveries,
    });
    if p.dry_run {
        data["body"] = serde_json::from_str(&body.json).expect("build checked the JSON body");
    }
    Ok(data)
}

// Resolve each configured credential once, even for an env diagnostic. Path
// metadata is informational only; only load_secret can authorize a read.
fn inspect(notify: &Notifier, src: SecretSource<'_>) -> (Value, Result<Secret>) {
    let loaded = load_secret(&src, &|name| notify.env(name));
    let data = if let Some(path) = src.secret_file {
        let meta = std::fs::symlink_metadata(path).ok();
        // SAFETY: geteuid has no arguments or failure mode.
        let uid = unsafe { libc::geteuid() };
        json!({
            "source":"file", "path":path, "present":meta.is_some(),
            "mode":meta.as_ref().map(|m| format!("{:04o}", m.mode() & 0o7777)),
            "owner_ok":meta.as_ref().map(|m| m.uid() == uid),
        })
    } else {
        json!({"source":"env", "name":src.secret_env, "present":loaded.is_ok()})
    };
    (data, loaded)
}

fn probe_result(name: &WebhookName, outcome: Outcome) -> Result<()> {
    match classify(&outcome) {
        Disposition::Delivered => Ok(()),
        Disposition::Rejected => Err(
            StrataError::new(Code::InvalidInput, "webhook test rejected")
                .with_detail(json!({"reason":"webhook_rejected", "hook":name})),
        ),
        Disposition::Retry => Err(StrataError::new(Code::Busy, "webhook test delivery failed")
            .with_detail(
                json!({"reason":"webhook_delivery_failed", "hook":name, "retry_safe":true}),
            )),
    }
}

pub(crate) fn webhook_test(core: &Core, name: &str, stop: &dyn Fn() -> bool) -> Result<Value> {
    let (name, hook) = core
        .snapshot()?
        .config
        .webhooks
        .iter()
        .find(|(key, hook)| key.as_str() == name && subscribed(hook, WEBHOOK_EVENT_TEST))
        .ok_or_else(|| invalid("webhook_hook"))?;
    let notify = &core.notify;
    let fields = fields(
        &WebhookEmitParams {
            event: WEBHOOK_EVENT_TEST.into(),
            ..Default::default()
        },
        notify.now(),
    )?;
    // Reuse the request and audit projections, not the queue or retry state.
    let mut job = Job {
        at: fields.timestamp,
        hook: name.clone(),
        body: build(&fields)?.json,
        event: fields.event,
        event_id: fields.event_id,
        source: Source::Rpc,
        attempts: 1,
        retry_at_ms: None,
        first: None,
    };
    let (secret, key) = inspect(notify, SecretSource::from_config(name, hook));
    let (bearer, token) = SecretSource::bearer_from_config(name, hook)
        .map(|src| inspect(notify, src))
        .unzip();
    let draining = || {
        StrataError::new(Code::Busy, "the daemon is draining")
            .with_detail(json!({"reason":"draining"}))
    };
    let credentials = key.and_then(|key| Ok((key, token.transpose()?)));
    // The probe bypasses subscriptions, not the per-hook safety cap. Like
    // emit, charge at admission, never hold the queue mutex across a POST.
    let attempt = match credentials {
        Err(e) => Err(e),
        Ok(_) if stop() || core.drain.drain_requested() => Err(draining()),
        Ok(_) if !notify.lock().admit_probe(name, notify.now()) => {
            job.attempts = 0;
            Err(StrataError::new(Code::Busy, "webhook hourly limit reached")
                .with_detail(json!({"reason":"webhook_delivery_failed", "hook":name,
                    "rate_limited":true, "retry_safe":true})))
        }
        Ok((key, token)) => {
            let request = job.request(hook, &key, token.as_ref());
            post(core, stop, name, &request).ok_or_else(draining)
        }
    };
    let response = attempt.as_ref().ok().copied();
    let result = attempt.and_then(|outcome| probe_result(name, outcome));
    let outcome = if job.attempts == 0 {
        "rate_limited"
    } else if result.is_ok() {
        "test_ok"
    } else {
        "test_failed"
    };
    notify.record(&job, Some(hook), outcome, response, None);
    let signed_at = response.map(|r| r.signed_at);
    let status = response.and_then(|r| match r.result {
        PostResult::Http(code) => Some(code),
        _ => None,
    });
    let data = json!({
        "hook": name, "url":endpoint(hook), "secret":secret, "bearer":bearer,
        "signature_header":hook.signature_header, "headers":hook.headers.keys().collect::<Vec<_>>(),
        "events":hook.events,
        "request":{
            "event":job.event, "event_id":job.event_id, "bytes":job.body.len(),
            "signed_at":signed_at, "signature":signed_at.map(|t| format!("t={t},v1=<redacted>")),
        },
        "response":{"http_status":status, "ok":result.is_ok(), "duration_ms":response.map(|r| r.duration.as_millis())},
        "audit_error":notify.audit.last_error(),
    });
    match result {
        Ok(()) => Ok(data),
        Err(mut e) => {
            e.detail.get_or_insert(Value::Null)["diagnostic"] = data;
            Err(e)
        }
    }
}
