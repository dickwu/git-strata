//! The json-lines client (cli.md §3.4): one connection per call, one
//! request line, one reply line. Ids are decimal strings counting from 1.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use strata_types::{Code, StrataError, redact};

mod deadline;
pub mod deps;
mod drain_idle;
pub mod launch_gate;
pub mod safe_file;
pub use drain_idle::{DrainIdle, drain_idle, not_idle_blockers};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The next request id (one counter per process, shared with the cli's
/// interruptible calls).
pub fn next_id() -> String {
    NEXT_ID.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Whether a call writes (a broken connection after sending is then
/// `Unknown socket_closed`) or only reads (`Busy daemon_down`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
}

/// A failed call. `Down` means nothing was sent: the socket did not accept
/// a connection (the local read-only path may take over).
#[derive(Debug)]
pub enum CallError {
    Down(StrataError),
    Failed(StrataError),
    /// Exact legacy parser refusal, distinguished before normalizing wire errors.
    UnknownClientField(StrataError),
    /// A legacy prepare parser rejected the optional run locator before dispatch.
    UnknownMemoryRun(StrataError),
    /// A replacement daemon rejected the optional flow diagnostic before dispatch.
    UnknownFlowDiagnostics(StrataError),
    Timeout {
        method: String,
        waited: Duration,
        phase: &'static str,
        kind: Kind,
        sent: bool,
    },
}

impl CallError {
    pub fn into_error(self) -> StrataError {
        match self {
            CallError::Down(e)
            | CallError::Failed(e)
            | CallError::UnknownClientField(e)
            | CallError::UnknownMemoryRun(e)
            | CallError::UnknownFlowDiagnostics(e) => e,
            CallError::Timeout {
                method,
                waited,
                phase,
                kind,
                sent,
            } => {
                let in_progress = kind == Kind::Write && sent;
                let message = if in_progress {
                    format!(
                        "{method} may still run in the daemon after {:.3}s; it was not cancelled",
                        waited.as_secs_f64()
                    )
                } else {
                    format!(
                        "{method} timed out after {:.3}s; nothing was changed by this request",
                        waited.as_secs_f64()
                    )
                };
                let mut detail = json!({ "reason": "client_timeout", "method": method,
                    "waited_secs": waited.as_secs_f64(), "phase": phase, "request_sent": sent,
                    "fix": if in_progress { "run git-strata status to inspect the result; do not retry, gc, or rm" }
                        else { "back off before retrying" } });
                if in_progress {
                    detail["outcome"] = json!("in_progress");
                }
                StrataError::new(
                    if in_progress {
                        Code::Unknown
                    } else {
                        Code::Busy
                    },
                    message,
                )
                .with_detail(detail)
            }
        }
    }
}

impl From<CallError> for StrataError {
    fn from(e: CallError) -> StrataError {
        e.into_error()
    }
}

pub fn daemon_down(socket: &Path) -> StrataError {
    StrataError::new(Code::Busy, "the daemon is not running; ask the human to run `git-strata daemon start`")
        .with_detail(json!({ "reason": "daemon_down", "socket": socket.to_string_lossy(), "socket_exists": socket.symlink_metadata().is_ok() }))
}

/// Whether something accepts connections on `socket` (the probe sends
/// nothing).
pub fn listening(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

/// Send `method` with `params`; the reply's `data`, or its error as is.
pub fn call(socket: &Path, method: &str, params: Value, kind: Kind) -> Result<Value, CallError> {
    call_request(socket, Request::new(method, &params), kind, None)
}

/// `call` with one total wall-clock budget, including connect, send and reply.
pub fn call_within(
    socket: &Path,
    method: &str,
    params: Value,
    kind: Kind,
    budget: Duration,
) -> Result<Value, CallError> {
    call_request(socket, Request::new(method, &params), kind, Some(budget))
}

/// Check the feature on the same status reply the caller uses to identify the daemon.
pub fn require_feature(status: &Value, feature: &str) -> Result<(), StrataError> {
    if status["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|value| value.as_str() == Some(feature)))
    {
        return Ok(());
    }
    Err(StrataError::new(
        Code::Unsupported,
        format!("the daemon does not support {feature}; install a matching git-strata"),
    )
    .with_detail(json!({"reason": "daemon_too_old", "feature": feature})))
}

/// Build the parameters for a 120 s drain acquisition or renewal.
pub fn drain_on_params(lease_id: Option<&str>) -> Value {
    let mut params = json!({"on": true, "ttl_s": 120});
    if let Some(id) = lease_id {
        params["lease_id"] = json!(id);
    }
    params
}

/// Acquire a 120 s drain lease, or renew the lease identified by `lease_id`.
pub fn drain_on(
    socket: &Path,
    lease_id: Option<&str>,
    budget: Duration,
) -> Result<String, StrataError> {
    drain_lease_id(call_drain(socket, drain_on_params(lease_id), budget, None)?)
}

/// Acquire a lease only after checking the expected daemon on the same stream.
/// A replacement at the socket path cannot receive this stream's drain request.
pub fn drain_acquire(
    socket: &Path,
    budget: Duration,
    is_expected_daemon: impl Fn(&Value) -> bool,
) -> Result<String, StrataError> {
    drain_lease_id(call_drain(
        socket,
        drain_on_params(None),
        budget,
        Some(&is_expected_daemon),
    )?)
}

fn drain_lease_id(reply: Value) -> Result<String, StrataError> {
    reply["lease_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            StrataError::new(Code::Unknown, "the daemon did not return a drain lease id")
                .with_detail(json!({"reason": "invalid_drain_reply"}))
        })
}

/// The daemon feature for the soft drain phase (`drain {prepare}`).
pub const DRAIN_PREPARE_FEATURE: &str = "daemon.drain_prepare";

/// Whether the status lists `feature`.
pub fn has_feature(status: &Value, feature: &str) -> bool {
    require_feature(status, feature).is_ok()
}

/// Build the parameters for starting or renewing (120 s) or ending the soft phase.
pub fn drain_prepare_params(on: bool) -> Value {
    if on {
        json!({"prepare": true, "ttl_s": 120})
    } else {
        json!({"prepare": false})
    }
}

/// Start or renew (`on`) or end the soft drain phase: background passes
/// yield while writes still run. Only for a daemon with
/// [`DRAIN_PREPARE_FEATURE`]; older daemons refuse the parameters.
pub fn drain_prepare(socket: &Path, on: bool, budget: Duration) -> Result<Value, StrataError> {
    call_drain(socket, drain_prepare_params(on), budget, None)
}

/// Build the parameters for releasing a drain lease by its id.
pub fn drain_cancel_params(lease_id: &str) -> Value {
    json!({"on": false, "lease_id": lease_id})
}

/// Release this drain lease. The daemon can also release a sealed hold with its id.
pub fn drain_cancel(socket: &Path, lease_id: &str, budget: Duration) -> Result<(), StrataError> {
    call_drain(socket, drain_cancel_params(lease_id), budget, None)?;
    Ok(())
}

/// Build the parameters for sealing a drain lease.
pub fn drain_seal_params(lease_id: &str, then: &str) -> Value {
    json!({"seal": true, "lease_id": lease_id, "then": then})
}

/// Seal this drain lease with the daemon's atomic idle check.
pub fn drain_seal(
    socket: &Path,
    lease_id: &str,
    then: &str,
    budget: Duration,
) -> Result<(), StrataError> {
    call_drain(socket, drain_seal_params(lease_id, then), budget, None)?;
    Ok(())
}

fn call_drain(
    socket: &Path,
    params: Value,
    budget: Duration,
    expected_daemon: Option<&dyn Fn(&Value) -> bool>,
) -> Result<Value, StrataError> {
    let started = Instant::now();
    let until = started.checked_add(budget).ok_or_else(|| {
        StrataError::new(
            Code::InvalidInput,
            "timeout exceeds the monotonic clock range",
        )
        .with_detail(json!({"reason": "timeout_budget"}))
    })?;
    let timeout = |phase, sent| {
        CallError::Timeout {
            method: "drain".into(),
            waited: started.elapsed(),
            phase,
            kind: Kind::Write,
            sent,
        }
        .into_error()
    };
    let mut stream = deadline::connect(socket, until).map_err(|error| {
        if error.kind() == ErrorKind::TimedOut {
            timeout("connect", false)
        } else {
            daemon_down(socket)
        }
    })?;
    if let Some(is_expected_daemon) = expected_daemon {
        let status = call_on_stream(
            socket,
            Request::new("daemon_status", &json!({"verify": false})),
            Kind::Read,
            started,
            Some(until),
            &mut stream,
        )?;
        check_drain_peer(&status, is_expected_daemon)?;
    }

    let id = next_id();
    let line = format!(
        "{}\n",
        json!({"id": id, "method": "drain", "params": params})
    );
    let mut bytes = line.as_bytes();
    while !bytes.is_empty() {
        let left = deadline::remaining(until).map_err(|_| timeout("send", false))?;
        stream
            .set_write_timeout(Some(left))
            .map_err(|_| daemon_down(socket))?;
        match stream.write(bytes) {
            Ok(n) if n > 0 => bytes = &bytes[n..],
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(timeout("send", false));
            }
            _ => return Err(daemon_down(socket)),
        }
    }

    // Once the newline was sent, a missing or malformed reply leaves the
    // drain write uncertain. Keep that distinction in all three wrappers.
    let closed = || {
        StrataError::new(
            Code::Unknown,
            "the daemon connection closed after the drain request was sent",
        )
        .with_detail(json!({"reason": "socket_closed", "method": "drain"}))
    };
    let mut reply = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let left = deadline::remaining(until).map_err(|_| timeout("reply", true))?;
        stream.set_read_timeout(Some(left)).map_err(|_| closed())?;
        match stream.read(&mut buffer) {
            Ok(0) => return Err(closed()),
            Ok(n) => {
                if let Some(end) = buffer[..n].iter().position(|byte| *byte == b'\n') {
                    reply.extend_from_slice(&buffer[..end]);
                    return parse_drain_reply(&id, &reply);
                }
                reply.extend_from_slice(&buffer[..n]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(timeout("reply", true));
            }
            Err(_) => return Err(closed()),
        }
    }
}

fn check_drain_peer(
    status: &Value,
    is_expected_daemon: &dyn Fn(&Value) -> bool,
) -> Result<(), StrataError> {
    if !is_expected_daemon(status) {
        return Err(
            StrataError::new(Code::Busy, "the daemon changed while preparing to restart")
                .with_detail(json!({"reason": "daemon_identity_changed"})),
        );
    }
    require_feature(status, "daemon.drain")?;
    match status.get("draining") {
        Some(Value::Null) => Ok(()),
        Some(Value::Object(_)) => Err(StrataError::new(
            Code::Busy,
            "another operation is draining the daemon",
        )
        .with_detail(json!({"reason": "draining"}))),
        _ => Err(StrataError::new(
            Code::InvalidInput,
            "the daemon did not report a valid drain lease status",
        )
        .with_detail(json!({"reason": "invalid_drain_status"}))),
    }
}

fn parse_drain_reply(id: &str, frame: &[u8]) -> Result<Value, StrataError> {
    let invalid = || {
        StrataError::new(Code::Unknown, "the daemon sent an invalid drain reply")
            .with_detail(json!({"reason": "rpc_failed", "method": "drain"}))
    };
    let line = std::str::from_utf8(frame).map_err(|_| invalid())?;
    // The shared parser tolerates missing envelope fields. Drain writes need
    // an explicit refusal or a success with an actual data object.
    let reply: Value = serde_json::from_str(line).map_err(|_| invalid())?;
    match reply["ok"].as_bool() {
        Some(true) if reply["data"].is_object() => {}
        Some(false) => {}
        _ => return Err(invalid()),
    }
    parse_reply("drain", id, line).map_err(|error| {
        let mut error = error.into_error();
        if error.code == Code::InvalidInput
            && let Some(detail) = &error.detail
            && (detail["reason"] == "rpc_id"
                || (detail["reason"] == "rpc_failed" && detail["rpc"] != "Failed"))
        {
            error.code = Code::Unknown;
        }
        error
    })
}

/// A service request. The CLI sets `client` only for a negotiated call.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub method: &'a str,
    pub params: &'a Value,
    pub client: Option<&'a str>,
    /// The envelope `request_id` (daemon feature `envelope.request_id`):
    /// the same id on every retry of one write, so it runs once.
    pub request_id: Option<&'a str>,
}

impl<'a> Request<'a> {
    pub fn new(method: &'a str, params: &'a Value) -> Self {
        Self {
            method,
            params,
            client: None,
            request_id: None,
        }
    }

    pub fn body(self, id: &str) -> String {
        let mut envelope = json!({"id": id, "method": self.method, "params": self.params});
        if let Some(version) = self.client {
            envelope["client"] = json!(version);
        }
        if let Some(rid) = self.request_id {
            envelope["request_id"] = json!(rid);
        }
        envelope.to_string()
    }
}

pub fn call_request(
    socket: &Path,
    request: Request<'_>,
    kind: Kind,
    budget: Option<Duration>,
) -> Result<Value, CallError> {
    let method = request.method;
    let started = Instant::now();
    let until = budget
        .map(|b| {
            started.checked_add(b).ok_or_else(|| {
                CallError::Failed(
                    StrataError::new(
                        Code::InvalidInput,
                        "timeout exceeds the monotonic clock range",
                    )
                    .with_detail(json!({"reason":"timeout_budget"})),
                )
            })
        })
        .transpose()?;
    let timeout = |phase, sent| CallError::Timeout {
        method: method.into(),
        waited: started.elapsed(),
        phase,
        kind,
        sent,
    };
    let mut stream = match until {
        Some(until) => deadline::connect(socket, until),
        None => UnixStream::connect(socket),
    }
    .map_err(|e| {
        if e.kind() == ErrorKind::TimedOut {
            timeout("connect", false)
        } else {
            CallError::Down(daemon_down(socket))
        }
    })?;
    call_on_stream(socket, request, kind, started, until, &mut stream)
}

// Separate the connected stream so the shed EPIPE race can be tested with a
// half-closed UnixStream pair, without scheduling assumptions or a live daemon.
// Carry the original clock and deadline through so connecting uses the same budget.
fn call_on_stream(
    socket: &Path,
    request: Request<'_>,
    kind: Kind,
    started: Instant,
    until: Option<Instant>,
    stream: &mut UnixStream,
) -> Result<Value, CallError> {
    let method = request.method;
    let timeout = |phase, sent| CallError::Timeout {
        method: method.into(),
        waited: started.elapsed(),
        phase,
        kind,
        sent,
    };
    let id = next_id();
    let mut line = request.body(&id);
    line.push('\n');
    let broken = |sent| {
        match kind {
        Kind::Write if sent => CallError::Failed(
            StrataError::new(
                Code::Unknown,
                "the connection to the daemon closed after the request was sent; see `git-strata status`",
            )
            .with_detail(json!({ "reason": "socket_closed", "method": method })),
        ),
        _ => CallError::Failed(daemon_down(socket)),
    }
    };
    let mut bytes = line.as_bytes();
    while !bytes.is_empty() {
        if let Some(until) = until {
            let left = deadline::remaining(until).map_err(|_| timeout("send", false))?;
            if stream.set_write_timeout(Some(left)).is_err() {
                break;
            }
        }
        match stream.write(bytes) {
            Ok(0) => break,
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e)
                if until.is_some()
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                if kind == Kind::Read && until.is_some_and(|end| deadline::remaining(end).is_ok()) {
                    break;
                }
                return Err(timeout("send", false));
            }
            Err(_) => break,
        }
    }
    // Only the final newline makes this a dispatchable request.
    let sent = bytes.is_empty();
    if !sent && kind == Kind::Write {
        return Err(broken(false));
    }
    read_reply(stream, until, sent, &timeout, &broken)
        .and_then(|reply| parse_reply(method, &id, &reply))
}

/// The reply line after the request (`sent`: its final newline went out).
fn read_reply(
    stream: &mut UnixStream,
    until: Option<Instant>,
    sent: bool,
    timeout: &dyn Fn(&'static str, bool) -> CallError,
    broken: &dyn Fn(bool) -> CallError,
) -> Result<String, CallError> {
    // The shed path replies before reading, then closes. A read may hit EPIPE
    // with a reply already queued; consume that line without resending.
    let mut reply = Vec::new();
    let mut buf = [0u8; 8192];
    let mut nonblocking = false;
    loop {
        if let Some(until) = until {
            let left = deadline::remaining(until).map_err(|_| timeout("reply", sent))?;
            if !nonblocking && stream.set_read_timeout(Some(left)).is_err() {
                // macOS rejects SO_RCVTIMEO once the peer has closed (after
                // EPIPE, or a daemon that replied and closed before this
                // side armed its timeout) while queued bytes remain
                // readable. Read them without blocking; never wait under an
                // old, longer timeout.
                if stream.set_nonblocking(true).is_err() {
                    return Err(broken(sent));
                }
                nonblocking = true;
            }
        }
        match stream.read(&mut buf) {
            Ok(0) => return Err(broken(sent)),
            Ok(n) => {
                if let Some(end) = buf[..n].iter().position(|b| *b == b'\n') {
                    reply.extend_from_slice(&buf[..=end]);
                    break;
                }
                reply.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e)
                if until.is_some()
                    && !nonblocking
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Err(timeout("reply", sent));
            }
            Err(_) => return Err(broken(sent)),
        }
    }
    String::from_utf8(reply).map_err(|_| broken(sent))
}

/// One reply line (without or with its newline) checked against the
/// request id: its `data`, or its error.
pub fn parse_reply(method: &str, id: &str, reply: &str) -> Result<Value, CallError> {
    let v: Value = serde_json::from_str(reply.trim_end()).map_err(|e| {
        CallError::Failed(
            StrataError::new(
                Code::InvalidInput,
                format!("the daemon's reply is not JSON: {e}"),
            )
            .with_detail(json!({ "reason": "rpc_failed", "method": method })),
        )
    })?;
    // The fd-reserve shed envelope is the only null-id exception.
    let shed = v.get("id") == Some(&Value::Null)
        && v.get("ok") == Some(&Value::Bool(false))
        && v["error"]["code"] == "Busy"
        && v["error"]["detail"]["reason"] == "too_many_open_files";
    if !shed && v.get("id") != Some(&Value::String(id.to_string())) {
        return Err(CallError::Failed(
            StrataError::new(Code::InvalidInput, "the daemon answered another request id")
                .with_detail(
                    json!({ "reason": "rpc_id", "method": method, "sent": id, "got": v.get("id") }),
                ),
        ));
    }
    if v.get("ok") == Some(&Value::Bool(true)) {
        return Ok(v.get("data").cloned().unwrap_or_else(|| json!({})));
    }
    let error = reply_error(method, v.get("error"));
    if v["ok"] == false
        && v["error"]["rpc"] == "Failed"
        && v["error"].get("code").is_none()
        && error.message == r#"unknown envelope field "client""#
    {
        return Err(CallError::UnknownClientField(error));
    }
    // A handler's InvalidInput can carry the same message and detail as
    // a normalized RPC error. Only the raw parser envelope proves refusal.
    let parser_refusal = v["ok"] == false
        && v["error"]["rpc"] == "Failed"
        && v["error"].as_object().is_some_and(|e| e.len() == 2)
        && v.get("data").is_none();
    if parser_refusal && method == "webhook_emit" {
        let message = error
            .message
            .strip_prefix("webhook_emit: ")
            .unwrap_or(&error.message);
        if message == "unknown field `diagnostics`"
            || message.starts_with("unknown field `diagnostics`, expected one of ")
        {
            return Err(CallError::UnknownFlowDiagnostics(error));
        }
    }
    if parser_refusal
        && method == "publish_prepare"
        && matches!(
            error
                .message
                .strip_prefix("publish_prepare: ")
                .unwrap_or(&error.message),
            "unknown field `memory_run`"
                | "unknown field `memory_run`, expected one of `group`, `message`, `message_for`"
                | "unknown field `memory_run`, expected one of `group`, `message`, `message_for`, `validate_group`"
        )
    {
        return Err(CallError::UnknownMemoryRun(error));
    }
    Err(CallError::Failed(error))
}

/// Older daemons can return an unmasked check, either directly or as
/// the cause of a cleanup error. Keep the surrounding outcome unchanged.
fn mask_check(err: &mut Value) {
    if let Some(cause) = err.get_mut("detail").and_then(|d| d.get_mut("cause"))
        && cause.is_object()
    {
        mask_check(cause);
    }
    if err["code"] != "CheckFailed" && err["code"] != "CheckMutates" {
        return;
    }
    if let Some(command) = err["detail"]["command"].as_str() {
        let safe = redact::check_command(command);
        if !command.is_empty()
            && let Some(message) = err["message"].as_str()
        {
            // Older messages can quote the full original command.
            err["message"] = Value::String(message.replace(command, &safe));
        }
        err["detail"]["command"] = Value::String(safe);
    }
    if let Some(Value::String(message)) = err.get_mut("message") {
        *message = redact::diagnostic(message);
    }
    if let Some(Value::String(output)) = err.get_mut("detail").and_then(|d| d.get_mut("output_tail"))
    {
        *output = redact::received_check_output(output);
    }
    if let Some(Value::String(error)) = err.get_mut("detail").and_then(|d| d.get_mut("spawn_error"))
    {
        *error = redact::diagnostic(error);
    }
}

/// The reply's error, with check diagnostics masked. The RPC-level names
/// (`UnknownMethod`, `Failed`) become `InvalidInput` (D7).
fn reply_error(method: &str, err: Option<&Value>) -> StrataError {
    let mut err = err.cloned().unwrap_or(Value::Null);
    mask_check(&mut err);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the daemon refused the request")
        .to_string();
    if let Some(rpc) = err.get("rpc").and_then(Value::as_str) {
        let reason = if rpc == "UnknownMethod" {
            "unknown_method"
        } else {
            "rpc_failed"
        };
        return StrataError::new(Code::InvalidInput, message)
            .with_detail(json!({ "reason": reason, "method": method, "rpc": rpc }));
    }
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .and_then(|c| Code::ALL.iter().find(|k| k.as_str() == c).copied());
    match code {
        Some(code) => {
            let mut e = StrataError::new(code, message);
            e.detail = err.get("detail").cloned().filter(|d| !d.is_null());
            e
        }
        None => StrataError::new(Code::InvalidInput, message)
            .with_detail(json!({ "reason": "rpc_failed", "method": method })),
    }
}

#[cfg(test)]
mod shed_tests {
    use super::*;

    const SHED: &[u8] = b"{\"id\":null,\"ok\":false,\"error\":{\"code\":\"Busy\",\"detail\":{\"reason\":\"too_many_open_files\"}}}\n";

    #[test]
    fn failed_send_consumes_queued_shed_for_reads_but_unsent_writes_are_down() {
        for budget in [None, Some(Duration::from_secs(1))] {
            for kind in [Kind::Read, Kind::Write] {
                let (mut client, mut server) = UnixStream::pair().unwrap();
                client.shutdown(std::net::Shutdown::Write).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                server.write_all(SHED).unwrap();
                server.shutdown(std::net::Shutdown::Write).unwrap();
                let started = Instant::now();
                let error = call_on_stream(
                    Path::new("fixture.sock"),
                    Request::new("daemon_status", &json!({})),
                    kind,
                    started,
                    budget.map(|b| started + b),
                    &mut client,
                )
                .unwrap_err()
                .into_error();
                assert_eq!(error.code, Code::Busy);
                assert_eq!(
                    error.detail.unwrap()["reason"],
                    if kind == Kind::Read {
                        "too_many_open_files"
                    } else {
                        "daemon_down"
                    }
                );
                if kind == Kind::Write {
                    let mut queued = Vec::new();
                    client.read_to_end(&mut queued).unwrap();
                    assert_eq!(queued, SHED, "an unsent write must not consume the reply");
                }
            }
        }
    }

    #[test]
    fn failed_read_send_consumes_queued_shed_when_budget_remains() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(SHED).unwrap();
        let started = Instant::now();
        // Force WouldBlock before the newline while a shed reply is queued.
        let error = call_on_stream(
            Path::new("fixture.sock"),
            Request::new(
                "daemon_status",
                &json!({ "large": "x".repeat(1024 * 1024) }),
            ),
            Kind::Read,
            started,
            Some(started + Duration::from_secs(1)),
            &mut client,
        )
        .unwrap_err()
        .into_error();
        assert_eq!(error.code, Code::Busy);
        assert_eq!(error.detail.unwrap()["reason"], "too_many_open_files");
    }

    /// The daemon answered the sent request and closed before this side
    /// armed its read timeout: macOS then rejects SO_RCVTIMEO (EINVAL) while
    /// the reply is still queued. The reply is read, not reported as a down
    /// daemon (the desktop tray's du-cancel test hit this under load).
    #[test]
    fn a_reply_queued_before_the_peer_closed_is_read_after_the_request_was_sent() {
        let reply = b"{\"id\":\"1\",\"ok\":true,\"data\":{}}\n";
        for kind in [Kind::Read, Kind::Write] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            server.write_all(reply).unwrap();
            drop(server);
            let started = Instant::now();
            let until = Some(started + Duration::from_secs(1));
            let timeout = |phase, sent| CallError::Timeout {
                method: "du".into(),
                waited: started.elapsed(),
                phase,
                kind,
                sent,
            };
            let broken =
                |_| CallError::Failed(daemon_down(Path::new("fixture.sock")));
            let read = read_reply(&mut client, until, true, &timeout, &broken);
            assert_eq!(read.unwrap().as_bytes(), reply, "{kind:?}");
            assert!(started.elapsed() < Duration::from_millis(500));
        }
    }

    #[test]
    fn failed_send_with_an_incomplete_reply_never_uses_the_old_timeout() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        server.write_all(&SHED[..SHED.len() - 1]).unwrap();
        // Keep the peer open: EOF must not hide an accidentally reused timeout.
        let started = Instant::now();
        let error = call_on_stream(
            Path::new("fixture.sock"),
            Request::new("daemon_status", &json!({})),
            Kind::Read,
            started,
            Some(started + Duration::from_millis(100)),
            &mut client,
        )
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(600));
        match error {
            CallError::Failed(e) => {
                // Nonblocking fallback when SO_RCVTIMEO fails after EPIPE.
                assert_eq!(e.code, Code::Busy);
                assert_eq!(e.detail.unwrap()["reason"], "daemon_down");
            }
            CallError::Timeout {
                phase: "reply",
                sent: false,
                ..
            } => {}
            other => panic!("unexpected incomplete shed reply: {other:?}"),
        }
    }

    #[test]
    fn connected_stream_keeps_the_original_deadline_and_elapsed_time() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let now = Instant::now();
        let started = now - Duration::from_millis(800);
        let error = call_on_stream(
            Path::new("fixture.sock"),
            Request::new("daemon_status", &json!({})),
            Kind::Read,
            started,
            Some(started + Duration::from_secs(1)),
            &mut client,
        )
        .unwrap_err();
        assert!(now.elapsed() < Duration::from_millis(600));
        match error {
            CallError::Timeout {
                phase: "reply",
                sent: true,
                waited,
                ..
            } => {
                assert!(waited >= Duration::from_millis(950));
            }
            other => panic!("unexpected deadline result: {other:?}"),
        }
    }
}
