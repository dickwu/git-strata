//! Per-command paths, RPC negotiation and retry settings.
use crate::wait::{Deadline, RetryBudget};
use std::time::Duration;

use serde_json::{Value, json};
use strata_types::{Code, Config, MIN_DAEMON, StrataError, release_version};

use crate::Result;
use crate::args::WaitArgs;
use crate::env::Paths;
use crate::rpc::{self, CallError, Kind, Request};
use crate::tty::Pins;

type Reply<T = Value> = std::result::Result<T, CallError>;

#[derive(Clone)]
pub struct Ctx {
    pub paths: Paths,
    pub wait: WaitArgs,
}

impl Ctx {
    pub fn from_env() -> Result<Ctx> {
        Self::with_wait(WaitArgs::default())
    }

    pub fn with_wait(wait: WaitArgs) -> Result<Ctx> {
        Ok(Ctx {
            paths: Paths::from_env()?,
            wait,
        })
    }

    pub fn config(&self) -> Result<Config> {
        self.paths.config()
    }

    pub fn pins(&self) -> Pins {
        Pins::load(&self.paths.pins)
    }

    /// The bootstrap call always uses the original envelope. No capability is
    /// cached in Ctx: the next operation can meet a different daemon.
    pub(crate) fn probe(&self, deadline: Option<&Deadline>) -> Reply {
        let mut retry = RetryBudget::new(&self.wait).map_err(CallError::Failed)?;
        self.probe_with(&mut retry, deadline)
    }

    fn probe_with(&self, retry: &mut RetryBudget, deadline: Option<&Deadline>) -> Reply {
        let params = json!({"verify":false});
        let probe = Request::new("daemon_status", &params);
        retry
            .run("daemon_status", &self.wait, deadline, || {
                let limit = crate::agent::PROBE_DEADLINE;
                let time = deadline
                    .and_then(Deadline::remaining)
                    .unwrap_or(limit)
                    .min(limit);
                rpc::call_request(&self.paths.socket, probe, Kind::Read, Some(time))
            })
            .and_then(check_daemon_version)
    }

    pub(crate) fn begin_call<'a>(
        &'a self,
        method: &'a str,
        kind: Kind,
        deadline: Option<&'a Deadline>,
    ) -> Reply<NegotiatedCall<'a>> {
        self.begin_with(method, kind, deadline, false)
    }

    /// A feature-gated call: the caller checks `status` and then sends through
    /// the same call, so the probe and the target share one retry budget
    /// (CR r2 #7). The gate needs the status, so a failed probe fails the call.
    pub(crate) fn begin_gated<'a>(
        &'a self,
        method: &'a str,
        kind: Kind,
        deadline: Option<&'a Deadline>,
    ) -> Reply<NegotiatedCall<'a>> {
        self.begin_with(method, kind, deadline, true)
    }

    fn begin_with<'a>(
        &'a self,
        method: &'a str,
        kind: Kind,
        deadline: Option<&'a Deadline>,
        gated: bool,
    ) -> Reply<NegotiatedCall<'a>> {
        let mut retry = RetryBudget::new(&self.wait).map_err(CallError::Failed)?;
        let status = if method == "daemon_status" {
            Value::Null
        } else {
            match self.probe_with(&mut retry, deadline) {
                Ok(status) => status,
                Err(other) if gated => return Err(other),
                Err(CallError::Failed(e)) if e.code == Code::InvalidInput => Value::Null,
                Err(CallError::Timeout { .. }) => Value::Null,
                Err(other) => return Err(other),
            }
        };
        let has = |feature: &str| {
            status["features"]
                .as_array()
                .is_some_and(|f| f.iter().any(|v| v == feature))
        };
        let client = has("envelope.client").then_some(env!("CARGO_PKG_VERSION"));
        let request_ids = kind == Kind::Write && has("envelope.request_id");
        Ok(NegotiatedCall {
            ctx: self,
            method,
            kind,
            deadline,
            retry,
            client,
            request_ids,
            status,
        })
    }

    pub fn call(&self, method: &str, params: Value, kind: Kind) -> Result<Value> {
        self.try_call(method, params, kind)
            .map_err(CallError::into_error)
    }

    pub fn try_call(&self, method: &str, params: Value, kind: Kind) -> Reply {
        self.call_until(method, params, kind, None)
    }

    pub(crate) fn call_within(
        &self,
        method: &str,
        params: Value,
        kind: Kind,
        budget: Duration,
    ) -> Reply {
        let deadline = Deadline::fixed(budget).map_err(CallError::Failed)?;
        self.call_until(method, params, kind, Some(&deadline))
    }

    pub(crate) fn call_until(
        &self,
        method: &str,
        params: Value,
        kind: Kind,
        deadline: Option<&Deadline>,
    ) -> Reply {
        self.begin_call(method, kind, deadline)?.send(&params)
    }

    pub fn call_interruptible(
        &self,
        method: &str,
        params: Value,
        kind: Kind,
    ) -> std::result::Result<Result<Value>, rpc::Stopped> {
        let mut operation = match self.begin_call(method, kind, None) {
            Ok(op) => op,
            Err(_) if crate::interrupt::STOP.load(std::sync::atomic::Ordering::SeqCst) => {
                return Err(rpc::Stopped::NotSent);
            }
            Err(error) => return Ok(Err(error.into_error())),
        };
        let rid = operation.fresh_request_id();
        let result = operation.attempt(rid.as_deref(), |client| {
            let request = Request {
                method,
                params: &params,
                client,
                request_id: rid.as_deref(),
            };
            match rpc::call_interruptible_request(
                &self.paths.socket,
                request,
                kind,
                &crate::interrupt::STOP,
            ) {
                Ok(result) => result.map(Ok),
                Err(stopped) => Ok(Err(stopped)),
            }
        });
        match result {
            Ok(result) => result.map(Ok),
            Err(error) => Ok(Err(error.into_error())),
        }
    }
}

/// One logical RPC, from its capability probe through the last parameter variant.
pub(crate) struct NegotiatedCall<'a> {
    ctx: &'a Ctx,
    method: &'a str,
    kind: Kind,
    deadline: Option<&'a Deadline>,
    retry: RetryBudget,
    client: Option<&'static str>,
    /// The daemon dedupes `request_id` and this is a write.
    request_ids: bool,
    pub(crate) status: Value,
}

impl NegotiatedCall<'_> {
    pub(crate) fn send(&mut self, params: &Value) -> Reply {
        let (ctx, method, kind, deadline) = (self.ctx, self.method, self.kind, self.deadline);
        // One id per parameter set: a second variant is a different request.
        let rid = self.fresh_request_id();
        let data = self.attempt(rid.as_deref(), |client| {
            rpc::call_request(
                &ctx.paths.socket,
                Request {
                    method,
                    params,
                    client,
                    request_id: rid.as_deref(),
                },
                kind,
                deadline.and_then(Deadline::remaining),
            )
        })?;
        if method == "daemon_status" {
            check_daemon_version(data)
        } else {
            Ok(data)
        }
    }

    pub(crate) fn fresh_request_id(&self) -> Option<String> {
        self.request_ids.then(new_request_id)
    }

    fn attempt<T>(
        &mut self,
        request_id: Option<&str>,
        mut send: impl FnMut(Option<&'static str>) -> Reply<T>,
    ) -> Reply<T> {
        let mut uncertain = None;
        self.retry
            .run(self.method, &self.ctx.wait, self.deadline, || {
                let reply = match send(self.client) {
                    Err(CallError::UnknownClientField(_)) if self.client.is_some() => {
                        self.client = None;
                        send(None)
                    }
                    other => other,
                };
                // A later parser refusal by a replacement daemon says
                // nothing about a previous attempt with this same ID.
                if matches!(self.method, "publish_prepare" | "webhook_emit")
                    && let Err(CallError::Failed(e)) = &reply
                    && e.detail.as_ref().is_some_and(|d| {
                        matches!(
                            d["reason"].as_str(),
                            Some("socket_closed" | "request_in_flight")
                        )
                    })
                {
                    uncertain = Some(e.clone());
                }
                reply.map_err(|e| ambiguous_is_retry_safe(e, request_id))
            })
            .map_err(|error| match (error, uncertain) {
                (
                    CallError::UnknownMemoryRun(_) | CallError::UnknownFlowDiagnostics(_),
                    Some(prior),
                ) => CallError::Failed(prior),
                (CallError::UnknownClientField(e), _) => CallError::Failed(e),
                (other, _) => other,
            })
    }
}

/// A write whose connection closed after it was sent may have run. With a
/// `request_id` the daemon replays a recorded reply instead of running it
/// again, so the same request may be sent again (slice 10c).
fn ambiguous_is_retry_safe(e: CallError, request_id: Option<&str>) -> CallError {
    match (e, request_id) {
        (CallError::Failed(mut e), Some(rid))
            if e.detail.as_ref().is_some_and(|d| d["reason"] == "socket_closed") =>
        {
            if let Some(d) = e.detail.as_mut().and_then(Value::as_object_mut) {
                d.insert("retry_safe".into(), json!(true));
                d.insert("request_id".into(), json!(rid));
            }
            CallError::Failed(e)
        }
        (e, _) => e,
    }
}

/// 32 hex digits from the system CSPRNG.
pub(crate) fn new_request_id() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: arc4random_buf writes exactly the length of this buffer.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    format!("{:032x}", u128::from_be_bytes(bytes))
}

/// MIN_DAEMON gate on a successful status reply. Every supported daemon
/// (v0.3.3 on) reports a release `version`; v0.2.0 answers without one, so a
/// missing or unparseable version is below the floor too (CR r2 #6).
fn check_daemon_version(status: Value) -> Reply {
    let floor = release_version(MIN_DAEMON).expect("release floor");
    let version = status["version"].as_str();
    if version
        .and_then(release_version)
        .is_some_and(|release| release >= floor)
    {
        return Ok(status);
    }
    let message = match version {
        Some(v) => format!("git-stratad {v} is too old; use {MIN_DAEMON} or later"),
        None => format!(
            "git-stratad reports no version, so it predates {MIN_DAEMON}; use {MIN_DAEMON} or later"
        ),
    };
    Err(CallError::Failed(
        StrataError::new(Code::Unsupported, message).with_detail(json!({
            "reason": "daemon_too_old",
            "daemon": status["version"].clone(),
            "min_daemon": MIN_DAEMON,
        })),
    ))
}
