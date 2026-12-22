//! §5.1a: waiting for the store instead of exiting.
//!
//! When `prepare` fails with an I/O error (EINTR while macOS TCC decides on
//! a removable volume, EPERM/EACCES before consent, a volume not mounted
//! yet), exiting would let launchd's `KeepAlive` restart the daemon every
//! ten seconds, each start asking TCC again. Instead `main` keeps the
//! instance lock, binds the socket, answers every request with
//! `Busy` / `store_unavailable` (so `daemon status` says why at once), and
//! retries with backoff (1 s doubling to 60 s). The error is logged once,
//! again only when it changes, and as a reminder every ten minutes.

use std::io::{self, BufReader};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_types::{Code, StrataError};

use crate::rpc::{self, Reply, Request};
use crate::{MAX_FRAME, Result};

/// The waiting knobs; [`Policy::PRODUCTION`] in `main`, short ones in tests.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// The first wait after a failure.
    pub first: Duration,
    /// The longest wait between attempts.
    pub cap: Duration,
    /// An unchanged error is logged again after this long.
    pub remind: Duration,
    /// How often a wait checks `stop`.
    pub tick: Duration,
}

impl Policy {
    pub const PRODUCTION: Policy = Policy {
        first: Duration::from_secs(1),
        cap: Duration::from_secs(60),
        remind: Duration::from_secs(600),
        tick: Duration::from_millis(100),
    };
}

/// Exponential backoff: `first`, doubling, capped at `cap`.
#[derive(Debug)]
pub struct Backoff {
    next: Duration,
    cap: Duration,
}

impl Backoff {
    pub fn new(first: Duration, cap: Duration) -> Backoff {
        Backoff {
            next: first.min(cap),
            cap,
        }
    }

    /// The wait before the next attempt; the one after doubles (to `cap`).
    pub fn next_delay(&mut self) -> Duration {
        let d = self.next;
        self.next = (self.next * 2).min(self.cap);
        d
    }
}

/// Decides whether an error line is printed: the first one, a changed one,
/// or an unchanged one `remind` after it was last printed.
#[derive(Debug)]
pub struct ErrorLog {
    remind: Duration,
    last: Option<(String, Instant)>,
}

impl ErrorLog {
    pub fn new(remind: Duration) -> ErrorLog {
        ErrorLog { remind, last: None }
    }

    pub fn should_log(&mut self, key: &str, now: Instant) -> bool {
        let log = match &self.last {
            None => true,
            Some((k, at)) => k != key || now.duration_since(*at) >= self.remind,
        };
        if log {
            self.last = Some((key.to_owned(), now));
        }
        log
    }
}

/// Whether a startup error is worth waiting out: it came from the file
/// system (`errno`, `io_kind` or `io` in its detail) and is not "another
/// daemon is running", a test-seam refusal, or an uncertain schema
/// migration COMMIT (store.md §4.4: only a fresh process re-runs WAL
/// recovery, so the daemon must exit and let launchd start a new one).
pub fn retryable(e: &StrataError) -> bool {
    let Some(d) = e.detail.as_ref() else {
        return false;
    };
    if matches!(
        d.get("reason").and_then(Value::as_str),
        Some("daemon_running" | "test_seams" | "no_instance_lock" | "migration_commit")
    ) {
        return false;
    }
    d.get("errno").is_some() || d.get("io_kind").is_some() || d.get("io").is_some()
}

/// The key two errors are "the same" by: code, message and errno.
fn error_key(e: &StrataError) -> String {
    let errno = e
        .detail
        .as_ref()
        .and_then(|d| d.get("errno"))
        .cloned()
        .unwrap_or(Value::Null);
    format!("{}|{}|{}", e.code, e.message, errno)
}

/// Run `attempt` until it succeeds, fails with an error `retryable` rejects
/// (returned as is), or `stop` is true (→ `Ok(None)`). `on_error` sees every
/// retryable failure with its attempt number and the wait that follows.
pub fn wait_until<T>(
    mut attempt: impl FnMut() -> Result<T>,
    policy: Policy,
    stop: &dyn Fn() -> bool,
    log: &dyn Fn(&str),
    on_error: &mut dyn FnMut(&StrataError, u32, Duration),
) -> Result<Option<T>> {
    let mut backoff = Backoff::new(policy.first, policy.cap);
    let mut errors = ErrorLog::new(policy.remind);
    let started = Instant::now();
    let mut n: u32 = 0;
    loop {
        if stop() {
            return Ok(None);
        }
        n += 1;
        match attempt() {
            Ok(v) => {
                if n > 1 {
                    log(&format!(
                        "store available after {n} attempts ({}s)",
                        started.elapsed().as_secs()
                    ));
                }
                return Ok(Some(v));
            }
            Err(e) if retryable(&e) => {
                let wait = backoff.next_delay();
                if errors.should_log(&error_key(&e), Instant::now()) {
                    log(&format!(
                        "{} (waiting for the store: attempt {n}, retrying in {}s, not exiting)",
                        e.message,
                        wait.as_secs_f32()
                    ));
                }
                on_error(&e, n, wait);
                let until = Instant::now() + wait;
                while Instant::now() < until {
                    if stop() {
                        return Ok(None);
                    }
                    std::thread::sleep(
                        policy
                            .tick
                            .min(until.saturating_duration_since(Instant::now())),
                    );
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Live daemon startup / store scan progress reported in `Busy` / `starting` replies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupProgress {
    pub stage: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub elapsed_ms: u64,
    pub indeterminate: bool,
}

/// Format a byte count for human-readable startup progress detail (e.g. `2.3 GiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * KIB;
    const GIB: f64 = 1024.0 * MIB;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// The first stage an attempt reports. It can still stop on the volume as the
/// last attempt did, so it does not end `store_unavailable`.
pub(crate) const OPENING_STORE: &str = "opening_store";

struct WaitInner {
    started_at: Instant,
    value: Value,
    progress: Option<StartupProgress>,
}

impl WaitInner {
    /// From `store_unavailable` back to `starting`. The time spent waiting
    /// for the store is not part of the startup that goes on now.
    fn resume(&mut self) {
        if self.value["state"] != "store_unavailable" {
            return;
        }
        self.value["state"] = json!("starting");
        if let Some(o) = self.value.as_object_mut() {
            o.remove("next_retry_in_ms");
        }
        self.started_at = Instant::now();
    }
}

/// What the waiting socket answers with; shared with `main`'s loop.
#[derive(Clone)]
pub struct WaitState(Arc<Mutex<WaitInner>>);

impl Default for WaitState {
    fn default() -> Self {
        let progress = StartupProgress {
            stage: OPENING_STORE.to_owned(),
            label: "Opening store".to_owned(),
            current: None,
            total: None,
            percent: None,
            detail: None,
            elapsed_ms: 0,
            indeterminate: true,
        };
        WaitState(Arc::new(Mutex::new(WaitInner {
            started_at: Instant::now(),
            value: json!({ "state": "starting", "since": unix_now(), "attempts": 0 }),
            progress: Some(progress),
        })))
    }
}

impl WaitState {
    /// Update the live startup progress snapshot. A stage past
    /// [`OPENING_STORE`] shows that the store is available again.
    pub fn set_progress(
        &self,
        stage: impl Into<String>,
        label: impl Into<String>,
        current: Option<u64>,
        total: Option<u64>,
        detail: Option<String>,
        indeterminate: bool,
    ) {
        let stage = stage.into();
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if stage != OPENING_STORE {
            inner.resume();
        }
        let percent = match (indeterminate, current, total) {
            (false, Some(c), Some(t)) if t > 0 => {
                Some(((c.saturating_mul(100)) / t).min(100) as u8)
            }
            _ => None,
        };
        inner.progress = Some(StartupProgress {
            stage,
            label: label.into(),
            current,
            total,
            percent,
            detail,
            elapsed_ms: inner.started_at.elapsed().as_millis() as u64,
            indeterminate,
        });
    }

    /// A failed attempt: `store_unavailable` with the error and the next try.
    pub fn failed(&self, e: &StrataError, attempts: u32, wait: Duration) {
        let mut inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        inner.value["state"] = json!("store_unavailable");
        inner.value["attempts"] = json!(attempts);
        inner.value["last_error"] = serde_json::to_value(e).unwrap_or(Value::Null);
        inner.value["last_error_at"] = json!(unix_now());
        inner.value["next_retry_in_ms"] = json!(wait.as_millis() as u64);
    }

    /// The store opened; the rest of startup (recover, tracking refs) is running.
    pub fn starting(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).resume();
    }

    pub fn snapshot(&self) -> Value {
        let inner = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut v = inner.value.clone();
        if v["state"].as_str() == Some("starting")
            && let Some(mut p) = inner.progress.clone()
        {
            p.elapsed_ms = inner.started_at.elapsed().as_millis() as u64;
            if let Ok(pv) = serde_json::to_value(&p) {
                v["startup_progress"] = pv;
            }
        }
        v
    }

    /// The error every request gets while waiting.
    pub fn error(&self) -> StrataError {
        let v = self.snapshot();
        let state = v["state"].as_str().unwrap_or("starting").to_owned();
        let message = match v["last_error"]["message"].as_str() {
            Some(m) if state == "store_unavailable" => {
                format!("git-stratad is waiting for its store: {m}")
            }
            _ => "git-stratad is starting".to_owned(),
        };
        let mut detail = v;
        detail["reason"] = json!(state);
        StrataError::new(Code::Busy, message).with_detail(detail)
    }

    pub fn reply(&self, req: &Request) -> Reply {
        Reply::error(&req.id, &self.error())
    }
}

/// Review P1-6: bind the socket and answer from `state` (`Busy starting`
/// at first) before the first store attempt, so a stall inside that attempt
/// (macOS TCC holding a syscall) never leaves the socket silent.
pub fn answer_early(socket: &Path, state: &WaitState) -> std::result::Result<Waiting, String> {
    crate::startup::bind(socket)
        .map_err(|e| e.message)
        .and_then(|l| Waiting::start(l, state.clone()).map_err(|e| e.to_string()))
}

/// The socket while waiting: every request gets [`WaitState::error`].
/// [`Waiting::finish`] stops accepting and hands the listener back, so the
/// real accept loop takes over the same socket (queued connections included).
pub struct Waiting {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<UnixListener>>,
    pub state: WaitState,
}

impl Waiting {
    pub fn start(listener: UnixListener, state: WaitState) -> io::Result<Waiting> {
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (st, s2) = (stop.clone(), state.clone());
        let thread = std::thread::Builder::new()
            .name("strata-waiting".into())
            .spawn(move || {
                // Review P1-3: at most MAX_CONNS connection threads at once.
                let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                while !st.load(Ordering::SeqCst) {
                    if live.load(Ordering::SeqCst) >= crate::startup::MAX_CONNS {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let s3 = s2.clone();
                            let l2 = live.clone();
                            l2.fetch_add(1, Ordering::SeqCst);
                            let spawned = std::thread::Builder::new()
                                .name("strata-waiting-conn".into())
                                .spawn(move || {
                                    if let Ok(mut w) = stream.try_clone() {
                                        // Like the real server: no read timeout; the peer owns the connection.
                                        let mut r = BufReader::new(stream);
                                        let mut h = |req: Request| s3.reply(&req);
                                        let _ = rpc::serve_connection(
                                            &mut r, &mut w, MAX_FRAME, &mut h,
                                        );
                                    }
                                    l2.fetch_sub(1, Ordering::SeqCst);
                                });
                            if spawned.is_err() {
                                live.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(20))
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
                listener
            })?;
        Ok(Waiting {
            stop,
            thread: Some(thread),
            state,
        })
    }

    /// Stop answering; the listener, back in blocking mode's hands of the caller.
    pub fn finish(mut self) -> Option<UnixListener> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().and_then(|t| t.join().ok())
    }

    /// Stop and remove the socket file (shutdown while still waiting).
    pub fn abandon(self, socket: &Path) {
        drop(self.finish());
        crate::launchd_socket::unlink(socket);
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn io_err(errno: i32) -> StrataError {
        strata_apfs::classify_io_error(
            &io::Error::from_raw_os_error(errno),
            strata_apfs::IoSide::Read,
            Path::new("/Volumes/X/.strata"),
        )
    }

    fn quick() -> Policy {
        Policy {
            first: Duration::from_millis(1),
            cap: Duration::from_millis(4),
            remind: Duration::from_secs(600),
            tick: Duration::from_millis(1),
        }
    }

    #[test]
    fn backoff_doubles_to_the_cap() {
        let mut b = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
        let got: Vec<u64> = (0..9).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(got, vec![1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn error_log_prints_first_changed_and_reminders_only() {
        let mut l = ErrorLog::new(Duration::from_secs(600));
        let t = Instant::now();
        assert!(l.should_log("a", t));
        assert!(!l.should_log("a", t + Duration::from_secs(10)));
        assert!(!l.should_log("a", t + Duration::from_secs(599)));
        assert!(l.should_log("a", t + Duration::from_secs(600)));
        assert!(l.should_log("b", t + Duration::from_secs(601)));
        assert!(!l.should_log("b", t + Duration::from_secs(602)));
    }

    #[test]
    fn retryable_is_io_errors_but_not_another_daemon() {
        assert!(retryable(&io_err(libc::EINTR)));
        assert!(retryable(&io_err(libc::EPERM)));
        assert!(retryable(&io_err(libc::EACCES)));
        let running = StrataError::new(Code::Exists, "another git-stratad is running")
            .with_detail(json!({ "reason": "daemon_running", "errno": 35 }));
        assert!(!retryable(&running));
        assert!(!retryable(&StrataError::new(
            Code::InvalidInput,
            "bad config"
        )));
        let uncertain = StrataError::new(Code::Unknown, "COMMIT of the schema migration failed")
            .with_detail(serde_json::json!({ "reason": "migration_commit", "outcome": "uncertain", "errno": libc::EIO }));
        assert!(
            !retryable(&uncertain),
            "an uncertain migration COMMIT exits for a fresh process"
        );
        let missing = StrataError::new(Code::InvalidInput, "repo x: /a does not exist")
            .with_detail(
                json!({ "reason": "missing", "io": "Interrupted system call (os error 4)" }),
            );
        assert!(retryable(&missing));
    }

    #[test]
    fn waits_out_eintr_logging_once_then_succeeds() {
        let lines = RefCell::new(Vec::<String>::new());
        let calls = Cell::new(0);
        let mut seen = Vec::new();
        let r = wait_until(
            || {
                calls.set(calls.get() + 1);
                if calls.get() < 4 {
                    Err(io_err(libc::EINTR))
                } else {
                    Ok("core")
                }
            },
            quick(),
            &|| false,
            &|l| lines.borrow_mut().push(l.to_owned()),
            &mut |_, n, w| seen.push((n, w.as_millis())),
        )
        .unwrap();
        assert_eq!(r, Some("core"));
        assert_eq!(calls.get(), 4);
        assert_eq!(seen, vec![(1, 1), (2, 2), (3, 4)]);
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("Interrupted system call") && lines[0].contains("not exiting"),
            "{lines:?}"
        );
        assert!(lines[1].contains("after 4 attempts"), "{lines:?}");
    }

    #[test]
    fn a_changed_error_is_logged_again() {
        let lines = RefCell::new(Vec::<String>::new());
        let calls = Cell::new(0);
        let _ = wait_until(
            || {
                calls.set(calls.get() + 1);
                match calls.get() {
                    1 | 2 => Err(io_err(libc::EINTR)),
                    3 => Err(io_err(libc::EPERM)),
                    _ => Ok(()),
                }
            },
            quick(),
            &|| false,
            &|l| lines.borrow_mut().push(l.to_owned()),
            &mut |_, _, _| {},
        );
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[1].contains("Operation not permitted"), "{lines:?}");
    }

    #[test]
    fn a_non_retryable_error_returns_at_once() {
        let calls = Cell::new(0);
        let r: Result<Option<()>> = wait_until(
            || {
                calls.set(calls.get() + 1);
                Err(StrataError::new(Code::InvalidInput, "bad config"))
            },
            quick(),
            &|| false,
            &|_| {},
            &mut |_, _, _| {},
        );
        assert_eq!(r.unwrap_err().message, "bad config");
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn stop_ends_the_wait() {
        let calls = Cell::new(0);
        let p = Policy {
            first: Duration::from_secs(3600),
            ..quick()
        };
        let r: Result<Option<()>> = wait_until(
            || {
                calls.set(calls.get() + 1);
                Err(io_err(libc::EINTR))
            },
            p,
            &|| calls.get() >= 1,
            &|_| {},
            &mut |_, _, _| {},
        );
        assert_eq!(r.unwrap(), None);
        assert_eq!(calls.get(), 1);
    }

    /// Review P1-6: the socket answers while the first attempt is still
    /// blocked (nothing has failed yet).
    #[test]
    fn the_socket_answers_during_a_blocked_first_attempt() {
        let dir = tempfile::Builder::new()
            .prefix("sw")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("d.sock");
        let state = WaitState::default();
        let w = answer_early(&sock, &state).unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let blocked = std::thread::spawn(move || {
            // A first prepare attempt stuck in a syscall.
            let _ = rx.recv_timeout(Duration::from_secs(30));
        });
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        assert_eq!(e.code, Code::Busy, "{e:?}");
        assert_eq!(e.detail.unwrap()["reason"], "starting");
        tx.send(()).unwrap();
        blocked.join().unwrap();
        state.failed(&io_err(libc::EINTR), 1, Duration::from_secs(1));
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        assert_eq!(e.detail.unwrap()["reason"], "store_unavailable");
        assert!(w.finish().is_some());
    }

    #[test]
    fn the_waiting_socket_answers_store_unavailable_and_hands_the_listener_back() {
        let dir = tempfile::Builder::new()
            .prefix("sw")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("d.sock");
        let state = WaitState::default();
        state.failed(&io_err(libc::EINTR), 3, Duration::from_secs(4));
        let w = Waiting::start(UnixListener::bind(&sock).unwrap(), state.clone()).unwrap();
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        assert_eq!(e.code, Code::Busy, "{e:?}");
        let d = e.detail.unwrap();
        assert_eq!(d["reason"], "store_unavailable", "{d}");
        assert_eq!(d["attempts"], 3, "{d}");
        assert_eq!(d["last_error"]["detail"]["errno"], libc::EINTR, "{d}");
        assert!(e.message.contains("waiting for its store"), "{}", e.message);
        state.starting();
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        assert_eq!(e.detail.unwrap()["reason"], "starting");
        let l = w.finish().expect("listener back");
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
        drop(l);
    }

    /// The volume came back: an attempt past opening the store is starting,
    /// and its progress shows instead of the old error and retry time.
    #[test]
    fn an_attempt_past_opening_the_store_is_starting_again() {
        let state = WaitState::default();
        let report = |stage: &str| {
            state.set_progress(stage, "label", None, None, None, true);
            state.error().detail.unwrap()
        };
        let earlier = |by: Duration| state.0.lock().unwrap().started_at -= by;
        earlier(Duration::from_secs(600));
        state.failed(&io_err(libc::EPERM), 3, Duration::from_secs(4));

        // The open itself can still wait for the same macOS prompt.
        let d = report("opening_store");
        assert_eq!(d["reason"], "store_unavailable", "{d}");
        assert_eq!(d["next_retry_in_ms"], 4000, "{d}");
        assert!(d.get("startup_progress").is_none(), "{d}");

        let d = report("quick_check");
        assert_eq!(d["reason"], "starting", "{d}");
        assert_eq!(d["state"], "starting", "{d}");
        assert_eq!(d["startup_progress"]["stage"], "quick_check", "{d}");
        assert!(d.get("next_retry_in_ms").is_none(), "{d}");
        assert_eq!(d["attempts"], 3, "{d}");
        assert_eq!(d["last_error"]["detail"]["errno"], libc::EPERM, "{d}");
        let elapsed = |d: &Value| d["startup_progress"]["elapsed_ms"].as_u64().unwrap();
        assert!(elapsed(&d) < 60_000, "the wait is not part of it: {d}");

        // The clock restarted once, not at every stage.
        earlier(Duration::from_secs(60));
        state.starting();
        assert!(elapsed(&report("scanning_sessions")) >= 60_000);

        // The attempt can still fail, for example on a repository.
        state.failed(&io_err(libc::EINTR), 4, Duration::from_secs(8));
        let d = state.error().detail.unwrap();
        assert_eq!(d["reason"], "store_unavailable", "{d}");
        assert_eq!(d["next_retry_in_ms"], 8000, "{d}");
        assert!(d.get("startup_progress").is_none(), "{d}");
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KiB");
        assert_eq!(format_bytes(15 * 1024 * 1024), "15.0 MiB");
        assert_eq!(format_bytes(2_469_606_195), "2.3 GiB");
    }

    #[test]
    fn startup_progress_transitions_and_non_blocking_status_replies() {
        let dir = tempfile::Builder::new()
            .prefix("sp")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("d.sock");
        let state = WaitState::default();
        let w = answer_early(&sock, &state).unwrap();

        // Initial opening_store stage is indeterminate.
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        assert_eq!(e.code, Code::Busy);
        let d = e.detail.unwrap();
        assert_eq!(d["reason"], "starting");
        assert_eq!(d["startup_progress"]["stage"], "opening_store");
        assert_eq!(d["startup_progress"]["indeterminate"], true);
        assert!(d["startup_progress"]["elapsed_ms"].as_u64().is_some());

        // Quick check stage carries store.db size and stays indeterminate with advancing elapsed_ms.
        state.set_progress(
            "quick_check",
            "Checking store integrity",
            None,
            None,
            Some("2.3 GiB store.db".to_owned()),
            true,
        );
        std::thread::sleep(Duration::from_millis(15));
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        let d = e.detail.unwrap();
        assert_eq!(d["startup_progress"]["stage"], "quick_check");
        assert_eq!(d["startup_progress"]["label"], "Checking store integrity");
        assert_eq!(d["startup_progress"]["detail"], "2.3 GiB store.db");
        assert_eq!(d["startup_progress"]["indeterminate"], true);
        assert!(d["startup_progress"]["percent"].is_null());
        assert!(d["startup_progress"]["elapsed_ms"].as_u64().unwrap() >= 10);

        // Scanning sessions stage is determinate with current, total, and percent.
        state.set_progress(
            "scanning_sessions",
            "Scanning sessions",
            Some(12),
            Some(48),
            None,
            false,
        );
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        let d = e.detail.unwrap();
        assert_eq!(d["startup_progress"]["stage"], "scanning_sessions");
        assert_eq!(d["startup_progress"]["current"], 12);
        assert_eq!(d["startup_progress"]["total"], 48);
        assert_eq!(d["startup_progress"]["percent"], 25);
        assert_eq!(d["startup_progress"]["indeterminate"], false);

        // When store_unavailable, startup_progress is omitted so error shape stays clean.
        state.failed(&io_err(libc::EINTR), 1, Duration::from_secs(1));
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        let d = e.detail.unwrap();
        assert_eq!(d["reason"], "store_unavailable");
        assert!(d.get("startup_progress").is_none());

        // Returning to starting restores startup_progress.
        state.starting();
        state.set_progress("ready", "Ready", Some(1), Some(1), None, false);
        let e =
            crate::client::call(&sock, "daemon_status", json!({ "verify": false })).unwrap_err();
        let d = e.detail.unwrap();
        assert_eq!(d["reason"], "starting");
        assert_eq!(d["startup_progress"]["stage"], "ready");
        assert_eq!(d["startup_progress"]["percent"], 100);

        assert!(w.finish().is_some());
    }
}
