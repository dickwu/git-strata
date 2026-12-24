//! Outbound webhook queue. Producers only validate and journal; one consumer
//! selects due work and drops the queue lock before credential or network I/O.

mod lifecycle;
mod outbox;
mod proposals;
mod rpc;
#[cfg(feature = "test-seams")]
pub(crate) mod seams;
mod status;

pub(crate) use rpc::{webhook_emit, webhook_test};
pub(crate) use status::status;

use std::ffi::OsString;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_notify::{
    Body, Disposition, ErrorKind, EventFields, Outcome, PostResult, Request, Secret, SecretSource,
    backoff, build, classify, load_secret,
};
use strata_types::{
    Code, Config, StrataError, WEBHOOK_EVENT_TEST, WebhookConfig, WebhookName,
    is_subscribable_webhook_event, serde_rfc3339,
};

use crate::Result;
use crate::audit::{AuditFile, ROTATE_BYTES};
use crate::request_ids::TTL;
use crate::startup::{Core, Options};
use outbox::{CAPACITY, Job, Outbox, millis};

const AUDIT: &str = "webhook-audit.jsonl";
const POLL: Duration = Duration::from_millis(20);
const ATTEMPTS: u32 = 4;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    #[default]
    Rpc,
    Daemon,
}

pub(crate) struct Notifier {
    queue: Mutex<Outbox>,
    wake: Condvar,
    proposals_due: AtomicBool,
    proposals_paused: AtomicBool,
    lifecycle_paused: AtomicBool,
    audit: AuditFile,
    #[cfg(feature = "test-seams")]
    seams: Option<seams::WebhookSeams>,
}

#[derive(Serialize)]
pub(crate) struct Delivery {
    pub hook: WebhookName,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<&'static str>,
}

type FirstAttempt = mpsc::Sender<Delivery>;

pub(crate) struct Emission {
    pub body: Body,
    pub deliveries: Vec<Delivery>,
}

impl Job {
    fn request<'a>(
        &'a self,
        config: &'a WebhookConfig,
        secret: &'a Secret,
        bearer: Option<&'a Secret>,
    ) -> Request<'a> {
        Request {
            config,
            secret,
            bearer,
            event: &self.event,
            event_id: &self.event_id,
            attempt: self.attempts,
            body: &self.body,
        }
    }
}

fn subscribed(hook: &WebhookConfig, event: &str) -> bool {
    hook.enabled && (event == WEBHOOK_EVENT_TEST || hook.events.iter().any(|e| e == event))
}

fn skip_reason(hook: &WebhookConfig) -> &'static str {
    if hook.enabled {
        "not_subscribed"
    } else {
        "disabled"
    }
}

fn invalid(reason: &'static str) -> StrataError {
    StrataError::new(Code::InvalidInput, "invalid webhook emission")
        .with_detail(json!({ "reason": reason }))
}

fn payload(config: &Config, fields: &EventFields, hooks: &[String]) -> Result<Body> {
    // webhook.test is exclusively a one-shot probe, never a durable emit.
    if !is_subscribable_webhook_event(&fields.event) {
        return Err(invalid("webhook_event"));
    }
    if hooks
        .iter()
        .any(|h| !config.webhooks.keys().any(|k| k.as_str() == h))
    {
        return Err(invalid("webhook_hook"));
    }
    if let Some(manifest) = &fields.handoff_manifest {
        let path = Path::new(manifest);
        let root = config.paths.root.join("handoff");
        if !path.is_absolute()
            || !path.starts_with(&root)
            || path == root
            || path.components().any(|c| c == Component::ParentDir)
        {
            return Err(invalid("webhook_manifest_path"));
        }
    }
    build(fields)
}

impl Notifier {
    pub fn open(opts: &Options) -> Self {
        let now = SystemTime::now();
        #[cfg(feature = "test-seams")]
        let now = opts.webhook_seams.as_ref().map_or(now, |s| s.clock.now());
        Self {
            queue: Mutex::new(Outbox::open(&opts.config_dir, now)),
            wake: Condvar::new(),
            proposals_due: AtomicBool::new(false),
            proposals_paused: AtomicBool::new(false),
            lifecycle_paused: AtomicBool::new(false),
            audit: AuditFile::new(opts.config_dir.join(AUDIT), ROTATE_BYTES),
            #[cfg(feature = "test-seams")]
            seams: opts.webhook_seams.clone(),
        }
    }

    /// Coalesce hints without taking the queue lock on a request thread.
    pub(crate) fn hint_proposals(&self) {
        self.proposals_due.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    fn now(&self) -> SystemTime {
        #[cfg(feature = "test-seams")]
        if let Some(s) = &self.seams {
            return s.clock.now();
        }
        SystemTime::now()
    }

    fn jitter(&self) -> u32 {
        #[cfg(feature = "test-seams")]
        if let Some(s) = &self.seams {
            return s.jitter_permille;
        }
        // SAFETY: arc4random_uniform takes a positive upper bound and no pointers.
        800 + unsafe { libc::arc4random_uniform(401) }
    }

    fn env(&self, name: &str) -> Option<OsString> {
        #[cfg(feature = "test-seams")]
        if let Some(s) = &self.seams {
            return (s.env)(name);
        }
        std::env::var_os(name)
    }

    fn lock(&self) -> MutexGuard<'_, Outbox> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `config` is the caller's admitted snapshot. An empty filter selects
    /// all hooks. Preflight the whole fan-out before returning a retry-safe
    /// refusal: no hook may already have been enqueued in that case.
    pub fn emit(
        &self,
        config: &Config,
        source: Source,
        fields: &EventFields,
        hooks: &[String],
    ) -> Result<Emission> {
        self.enqueue(config, source, fields, hooks, None)
    }

    fn enqueue(
        &self,
        config: &Config,
        source: Source,
        fields: &EventFields,
        hooks: &[String],
        first: Option<&FirstAttempt>,
    ) -> Result<Emission> {
        let body = payload(config, fields, hooks).inspect_err(|_| {
            // Inputs haven't passed validation. Do not echo any of them.
            self.audit(&json!({
                "ts": serde_rfc3339::format(&self.now()).ok(),
                "source": source, "outcome": "invalid",
            }));
        })?;
        let mut queue = self.lock();
        let now = self.now();
        let mut free = CAPACITY - queue.pending.len();
        let mut deliveries = Vec::new();
        for (name, hook) in &config.webhooks {
            if !hooks.is_empty() && !hooks.iter().any(|h| h == name.as_str()) {
                continue;
            }
            let (state, why) = if !subscribed(hook, &fields.event) {
                ("skipped", Some(skip_reason(hook)))
            } else if queue.seen(name, &fields.event_id, now) {
                ("deduped", None)
            } else if queue.limited(name, now) {
                ("rate_limited", None)
            } else if free == 0 {
                if source == Source::Rpc {
                    return Err(StrataError::new(Code::Busy, "webhook outbox is full")
                        .with_detail(
                            json!({ "reason": "webhook_queue_full", "retry_safe": true }),
                        ));
                }
                ("dropped", None)
            } else {
                free -= 1;
                ("queued", None)
            };
            deliveries.push(Delivery {
                hook: name.clone(),
                state,
                why,
            });
        }
        for delivery in &deliveries {
            let job = Job {
                at: now,
                hook: delivery.hook.clone(),
                event_id: fields.event_id.clone(),
                event: fields.event.clone(),
                body: body.json.clone(),
                source,
                attempts: 0,
                retry_at_ms: None,
                first: first.cloned(),
            };
            let hook = config.webhooks.get(&job.hook);
            if delivery.state == "queued" {
                if queue.unavailable || queue.put(&job).is_err() {
                    self.record(&job, hook, "dropped", None, None);
                    return Err(StrataError::new(Code::Unknown, "cannot persist webhook")
                        .with_detail(json!({ "reason": "webhook_outbox" })));
                }
                self.wake.notify_one();
            }
            self.record(&job, hook, delivery.state, None, None);
        }
        if deliveries.iter().all(|d| d.state == "skipped") {
            deliveries.clear();
        }
        Ok(Emission { body, deliveries })
    }

    fn credentials(
        &self,
        name: &WebhookName,
        hook: &WebhookConfig,
    ) -> Result<(Secret, Option<Secret>)> {
        let env = |name: &str| self.env(name);
        let secret = load_secret(&SecretSource::from_config(name, hook), &env)?;
        let bearer = SecretSource::bearer_from_config(name, hook)
            .map(|src| load_secret(&src, &env))
            .transpose()?;
        Ok((secret, bearer))
    }

    fn audit(&self, line: &serde_json::Value) {
        self.audit.record_with(line, |_| {
            tracing::warn!(result = "webhook_audit_write_failed");
        });
    }

    fn record(
        &self,
        job: &Job,
        hook: Option<&WebhookConfig>,
        outcome: &'static str,
        response: Option<Outcome>,
        delay: Option<Duration>,
    ) {
        // Project only identifiers, including on replay. Never serialize the
        // config, the request, an error detail or a general-purpose body map.
        #[derive(Default, Deserialize)]
        struct Tags {
            run_id: Option<String>,
            flow: Option<String>,
            step: Option<String>,
        }
        let tags: Tags = serde_json::from_str(&job.body).unwrap_or_default();
        let (status, exit) = match response.map(|r| r.result) {
            Some(PostResult::Http(code)) => (Some(code), Some(0)),
            Some(PostResult::CurlExit(code)) => (None, Some(code)),
            _ => (None, None),
        };
        let error = match response {
            Some(r) => r.error(),
            None if matches!(outcome, "rejected" | "test_failed") => Some(ErrorKind::Other),
            None => None,
        };
        self.audit(&json!({
            "ts": serde_rfc3339::format(&self.now()).ok(), "source": job.source,
            "hook": job.hook, "event": job.event, "event_id": job.event_id,
            "run_id": tags.run_id, "flow": tags.flow, "step": tags.step,
            "attempt": job.attempts, "outcome": outcome, "http_status": status,
            "duration_ms": response.map(|r| r.duration.as_millis()), "bytes": job.body.len(),
            "host": hook.and_then(endpoint).map(|url| url.host), "error": error, "curl_exit": exit,
            "next_retry_ms": delay.map(|d| d.as_millis()),
        }));
        tracing::debug!(hook = %job.hook, event = %job.event, event_id = %job.event_id, result = outcome);
    }
}

#[derive(Serialize)]
struct Endpoint<'a> {
    scheme: &'a str,
    host: &'a str,
    port: u16,
    path: &'static str,
}

// W2 has already checked the authority. Neither the audit nor the probe
// may see anything after it, including a query with no preceding slash.
fn endpoint(hook: &WebhookConfig) -> Option<Endpoint<'_>> {
    let (scheme, rest) = hook.url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains(['@', '\\']) {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !authority.ends_with(']') => (host, port.parse().ok()?),
        _ => (authority, if scheme == "https" { 443 } else { 80 }),
    };
    Some(Endpoint {
        scheme,
        host,
        port,
        path: "<redacted>",
    })
}

/// One iteration; the only consumer. Backoff is a due time on the job, so a
/// failing destination can't delay ready work for another destination.
fn step(core: &Core, stop: &dyn Fn() -> bool) -> std::io::Result<bool> {
    if stop() || core.drain.drain_requested() {
        return Ok(false);
    }
    let notify = &core.notify;
    let (index, mut job) = {
        let mut queue = notify.lock();
        if queue.unavailable {
            return Ok(false);
        }
        let now = notify.now();
        queue.maintain(now)?;
        let Some(index) = queue.due(now) else {
            return Ok(false);
        };
        (index, queue.pending[index].clone())
    };
    let hook = core.catalog.current().config.webhooks.get(&job.hook);
    let mut response = None;
    let mut delay = None;
    let outcome = if job.expired(notify.now()) {
        "expired"
    } else if job.attempts >= ATTEMPTS {
        // A crash after reserving the last attempt has an unknown result.
        "gave_up"
    } else if let Some(hook) = hook.filter(|h| subscribed(h, &job.event)) {
        let credentials = notify.credentials(&job.hook, hook);
        if stop() || core.drain.drain_requested() {
            return Ok(false);
        }
        job.attempts += 1;
        if let Ok((secret, bearer)) = credentials {
            // Charge durably before crossing the network boundary. A crash
            // during a POST can cost an attempt but cannot grant a fifth one.
            notify.lock().reserve(index, &job)?;
            let request = job.request(hook, &secret, bearer.as_ref());
            let Some(result) = post(core, stop, &job.hook, &request) else {
                // The lease or stop won the race with the reservation.
                job.attempts -= 1;
                notify.lock().reserve(index, &job)?;
                return Ok(false);
            };
            response = Some(result);
            match classify(&result) {
                Disposition::Delivered => "delivered",
                Disposition::Rejected => "rejected",
                Disposition::Retry if job.attempts >= ATTEMPTS => "gave_up",
                Disposition::Retry => {
                    let wait = backoff(job.attempts, notify.jitter());
                    job.retry_at_ms = Some(millis(notify.now() + wait));
                    delay = Some(wait);
                    "retry"
                }
            }
        } else {
            // Fail closed on either credential. Do not log StrataError:
            // even a safe diagnostic can contain a path or variable name.
            "rejected"
        }
    } else {
        "skipped"
    };
    let first = job.first.take();
    let mut queue = notify.lock();
    queue.finish(index, &job, outcome, response, notify.now());
    notify.record(&job, hook, outcome, response, delay);
    if let Some(tx) = first {
        // Unbounded channel, at most one message per queued hook. A timeout
        // drops the receiver without cancelling this job or its retries.
        let state = match outcome {
            "retry" => "retrying",
            "expired" | "gave_up" => "rejected",
            state => state,
        };
        let _ = tx.send(Delivery {
            hook: job.hook.clone(),
            state,
            why: (state == "skipped").then(|| hook.map_or("not_subscribed", skip_reason)),
        });
    }
    queue.maintain(notify.now())?;
    Ok(true)
}

fn post(
    core: &Core,
    stop: &dyn Fn() -> bool,
    name: &WebhookName,
    request: &Request<'_>,
) -> Option<Outcome> {
    if stop() {
        return None;
    }
    let pass = core.drain.background("webhook_delivery")?;
    let result = catch_unwind(AssertUnwindSafe(|| {
        let transport = core.opts.webhook_transport.as_ref();
        #[cfg(feature = "test-seams")]
        let response = seams::post(name.as_str(), transport, request);
        #[cfg(not(feature = "test-seams"))]
        let response = transport.post(request);
        response
    }));
    drop(pass);
    Some(result.unwrap_or_else(|_| {
        tracing::warn!(hook = %name, event = request.event, event_id = request.event_id, result = "transport_panicked");
        Outcome {
            result: PostResult::Other,
            duration: Duration::ZERO,
            signed_at: 0,
        }
    }))
}

pub(crate) fn run(core: &Core, stop: &dyn Fn() -> bool) {
    let mut proposals = proposals::Scanner::default();
    // Keep the polling loop responsive even when the disk is full, without
    // hammering the outbox (or repeating a warning) on every 20 ms tick.
    while !stop() {
        let wait = match catch_unwind(AssertUnwindSafe(|| {
            proposals.poll(core, stop, std::time::Instant::now());
            step(core, stop)
        })) {
            Ok(Ok(true)) => continue,
            Ok(Ok(false)) => POLL,
            failure => {
                let result = if failure.is_err() {
                    "webhook_delivery_panicked"
                } else {
                    "webhook_outbox_write_failed"
                };
                tracing::warn!(result);
                Duration::from_secs(2)
            }
        };
        let until = std::time::Instant::now() + wait;
        while !stop() {
            let slice = until
                .saturating_duration_since(std::time::Instant::now())
                .min(POLL);
            if slice.is_zero() {
                break;
            }
            let (_queue, timeout) = core
                .notify
                .wake
                .wait_timeout(core.notify.lock(), slice)
                .unwrap_or_else(|p| p.into_inner());
            if !timeout.timed_out() {
                break;
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/notify.rs"]
mod tests;
