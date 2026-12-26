//! Caller-aware single-flight reads. Pollers join; window callers wait out
//! poller flights and start their own read, preserving refresh-after-event gates.
//! Blocking tasks record before freeing their slot, publish the result, then notify
//! the renderer. Caller deadlines never cancel a flight or discard its late reply.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use strata_client::Kind;
use strata_types::Code;

use crate::error::GuiError;
use crate::state::SnapshotStore;
use crate::tray_snapshot::Stamp;
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Read {
    /// `daemon_status{verify:false}`: in-memory counters, milliseconds.
    DaemonStatus,
    /// `status{all:true}`: runs drift / open-file checks per session, so
    /// it is slow on a busy store. P1 lists sessions with it at low
    /// frequency until P2 adds `sessions_summary` (gui.md §8.1).
    Sessions,
    /// `status{session, chains:true}`: one session, the same
    /// per-workspace checks, plus each repo's publish chain (a daemon
    /// with status-perf computes chains only when asked; an older one
    /// rejects the field and is asked again without it, see `read`).
    Session(String),
    /// `du{refresh:false}`: the cached usage report.
    Du,
    /// `deps_list{repo:null}`: every deps proposal.
    DepsList,
    /// `gc{store:true, dry_run:true}`: what a gc would take, by count. It
    /// locks and writes nothing, but it goes over the store's blob rows, the
    /// files of those that nothing uses, the trash and every session's git
    /// links, so it is asked for when somebody looks at the trash, never
    /// polled.
    GcPreview,
    /// `daemon_status{verify:false, webhooks:true}`: the configured webhooks
    /// and how their last deliveries went (`daemon_status.webhooks`), asked
    /// for while a session's detail is open.
    Webhooks,
    /// `daemon_status{verify:false, runs:true}`: what the daemon's long work
    /// goes through, line by line (`daemon_status.runs`), asked for while a
    /// window shows it.
    Runs,
}

impl Read {
    pub fn method(&self) -> &'static str {
        match self {
            Read::DaemonStatus | Read::Webhooks | Read::Runs => "daemon_status",
            Read::Sessions | Read::Session(_) => "status",
            Read::Du => "du",
            Read::DepsList => "deps_list",
            Read::GcPreview => GC,
        }
    }

    /// The params exactly as sent; tests/fixtures/p1/requests.json holds
    /// the same objects and crates/git-strata/tests/gui_fixtures.rs sends
    /// them to the real daemon.
    pub fn params(&self) -> Value {
        match self {
            Read::DaemonStatus => json!({ "verify": false }),
            Read::Sessions => json!({ "cwd": null, "session": null, "all": true }),
            Read::Session(id) => {
                json!({ "cwd": null, "session": id, "all": false, "chains": true })
            }
            Read::Du => json!({ "refresh": false }),
            Read::DepsList => json!({ "repo": null }),
            Read::GcPreview => json!({ "repo": null, "store": true, "dry_run": true }),
            Read::Webhooks => json!({ "verify": false, "webhooks": true }),
            Read::Runs => json!({ "verify": false, "runs": true }),
        }
    }

    /// gui.md ⓪: daemon_status 5 s (an answer takes milliseconds; none
    /// means the daemon is stuck or out of descriptors); status{all} 60 s
    /// (slow but alive on a busy store).
    pub fn deadline(&self) -> Duration {
        Duration::from_secs(match self {
            Read::DaemonStatus | Read::Webhooks | Read::Runs => 5,
            Read::Sessions | Read::GcPreview => 60,
            Read::Session(_) => 30,
            Read::Du | Read::DepsList => 15,
        })
    }

    fn flight_key(&self) -> String {
        match self {
            Read::Session(id) => format!("status:{id}"),
            Read::Sessions => "status:*".to_string(),
            // Slots of their own: the status poll must not wait for these.
            Read::Webhooks => "daemon_status:webhooks".to_string(),
            Read::Runs => "daemon_status:runs".to_string(),
            other => other.method().to_string(),
        }
    }
}

#[derive(Clone)]
pub struct Daemon {
    socket: PathBuf,
    flights: Arc<Mutex<HashSet<String>>>,
    /// Tests shorten every deadline to this.
    deadline_override: Option<Duration>,
    reads: Arc<Mutex<ReadFlights>>,
    pub(crate) store: Arc<SnapshotStore>,
    clock: Arc<dyn Fn() -> Stamp + Send + Sync>,
}

type Reply = Result<Value, GuiError>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caller {
    Window,
    Poller,
}
struct ReadFlight {
    started_by: Caller,
    reply: watch::Receiver<Option<Reply>>,
}
#[derive(Default)]
struct ReadFlights {
    slots: HashMap<String, ReadFlight>,
    generations: HashMap<String, u64>,
}
struct ReadSlot {
    flights: Arc<Mutex<ReadFlights>>,
    key: String,
}
impl Drop for ReadSlot {
    fn drop(&mut self) {
        self.flights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .slots
            .remove(&self.key);
    }
}
async fn receive(mut rx: watch::Receiver<Option<Reply>>) -> Reply {
    loop {
        // A result may have arrived before this waiter subscribed.
        if let Some(reply) = rx.borrow().clone() {
            return reply;
        }
        if rx.changed().await.is_err() {
            return Err(GuiError::internal(
                "the request thread ended without a reply",
            ));
        }
    }
}

/// Frees the in-flight slot when the blocking call returns (not when the
/// caller stops waiting).
struct Flight {
    flights: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.flights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.key);
    }
}

impl Daemon {
    pub fn new(socket: PathBuf) -> Daemon {
        Daemon {
            socket,
            flights: Arc::new(Mutex::new(HashSet::new())),
            deadline_override: None,
            reads: Arc::default(),
            store: Arc::default(),
            clock: Arc::new(Stamp::now),
        }
    }

    pub fn with_deadline(mut self, d: Duration) -> Daemon {
        self.deadline_override = Some(d);
        self
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Take the in-flight slot `key`, or `request_in_flight` when it is
    /// already taken.
    fn take_flight(&self, key: String, method: &str) -> Result<Flight, GuiError> {
        if !self
            .flights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.clone())
        {
            return Err(GuiError::in_flight(method));
        }
        Ok(Flight {
            flights: self.flights.clone(),
            key,
        })
    }

    pub async fn read(&self, r: Read) -> Reply {
        self.read_as(r, Caller::Window).await
    }
    pub async fn poll_read(&self, r: Read) -> Reply {
        self.read_as(r, Caller::Poller).await
    }

    async fn read_as(&self, r: Read, caller: Caller) -> Reply {
        let deadline = self.deadline_override.unwrap_or_else(|| r.deadline());
        let wait_until = tokio::time::Instant::now() + deadline;
        let key = r.flight_key();
        let shared = matches!(r, Read::DaemonStatus | Read::Sessions | Read::DepsList);
        if caller == Caller::Poller {
            self.store.attempt(&r, (self.clock)());
        }
        loop {
            let (rx, waiting) = {
                let mut flights = self.reads.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(flight) = flights.slots.get(&key) {
                    if !shared || (caller == Caller::Window && flight.started_by == Caller::Window)
                    {
                        return Err(GuiError::in_flight(r.method()));
                    }
                    (flight.reply.clone(), caller == Caller::Window)
                } else {
                    let generation = if shared {
                        let generation = flights.generations.entry(key.clone()).or_default();
                        *generation += 1;
                        Some(*generation)
                    } else {
                        None
                    };
                    let started = (self.clock)();
                    if caller == Caller::Window {
                        self.store.attempt(&r, started);
                    }
                    let (tx, rx) = watch::channel(None);
                    flights.slots.insert(
                        key.clone(),
                        ReadFlight {
                            started_by: caller,
                            reply: rx.clone(),
                        },
                    );
                    let slot = ReadSlot {
                        flights: self.reads.clone(),
                        key: key.clone(),
                    };
                    let (socket, r, store, clock) = (
                        self.socket.clone(),
                        r.clone(),
                        self.store.clone(),
                        self.clock.clone(),
                    );
                    tokio::task::spawn_blocking(move || {
                        // This local drops before captured tx even on unwind. Closed watches
                        // therefore never leave a dead slot for a window waiter to spin on.
                        let guard = slot;
                        let (method, mut params) = (r.method(), r.params());
                        let result = match strata_client::call(
                            &socket,
                            method,
                            params.clone(),
                            Kind::Read,
                        ) {
                            Err(strata_client::CallError::Failed(e))
                                if predates_chains(&params, &e) =>
                            {
                                if let Some(o) = params.as_object_mut() {
                                    o.remove("chains");
                                }
                                strata_client::call(&socket, method, params, Kind::Read)
                            }
                            other => other,
                        }
                        .map_err(GuiError::from);
                        store.record(&r, generation, started, clock(), &result);
                        drop(guard);
                        let _ = tx.send(Some(result));
                        store.notify();
                    });
                    (rx, false)
                }
            };
            let expires = if waiting {
                wait_until
            } else {
                tokio::time::Instant::now() + deadline
            };
            match tokio::time::timeout_at(expires, receive(rx)).await {
                Err(_) => {
                    self.store.timeout(&r, (self.clock)());
                    return Err(GuiError::timeout(r.method(), r.deadline().as_secs()));
                }
                Ok(_) if waiting => {
                    // Discard the old flight, including errors/closed watches. Recheck
                    // under the lock; the wait budget never restarts for another poller.
                    if tokio::time::Instant::now() >= wait_until {
                        self.store.timeout(&r, (self.clock)());
                        return Err(GuiError::timeout(r.method(), r.deadline().as_secs()));
                    }
                }
                Ok(result) => return result,
            }
        }
    }
}

/// `deps_approve` params (gui-approve design, D2=b): `{proposal,
/// sessions}`, and `allow_cwd_holders` for "Move anyway". `sessions` is
/// `null` (every session the daemon finds on the repo) or a non-empty list;
/// `[]` is refused here, before any socket I/O (gui.md §5.4 item 3).
/// Nothing else is sent: the daemon's `DepsApproveParams` has
/// `deny_unknown_fields`, and the human gate is the daemon's own system
/// prompt, so the GUI has no field that could stand for it.
///
/// `allow_cwd_holders` moves a session past the programs that stand in its
/// workspace, as `git-strata deps approve --allow-cwd-holders` does. It has
/// to name that one session: the window shows the programs of no other.
pub fn approve_params(
    proposal: u64,
    sessions: Option<Vec<String>>,
    allow_cwd_holders: bool,
) -> Result<Value, GuiError> {
    if proposal == 0 {
        return Err(GuiError::new(
            Code::InvalidInput,
            "proposal ids start at 1",
            json!({ "reason": "bad_proposal", "proposal": proposal }),
        ));
    }
    if let Some(list) = &sessions {
        if list.is_empty() {
            return Err(GuiError::new(
                Code::InvalidInput,
                "an empty session list would approve nothing; send null for every session",
                json!({ "reason": "empty_sessions" }),
            ));
        }
        if list.iter().any(|s| s.trim().is_empty()) {
            return Err(GuiError::new(
                Code::InvalidInput,
                "a session id is empty",
                json!({ "reason": "bad_session" }),
            ));
        }
    }
    if allow_cwd_holders && sessions.as_ref().is_none_or(|list| list.len() != 1) {
        return Err(GuiError::new(
            Code::InvalidInput,
            "only one named session can move past the programs in its workspace",
            json!({ "reason": "one_session" }),
        ));
    }
    let mut params = json!({ "proposal": proposal, "sessions": sessions });
    if allow_cwd_holders {
        params["allow_cwd_holders"] = json!(true);
    }
    Ok(params)
}

impl Daemon {
    /// Send a write and wait for its answer, one of each method at a time.
    /// No deadline: giving up early would only turn a reply into "unknown",
    /// and the daemon would work on. The flight slot stays taken until the
    /// daemon answers, whoever still waits for it (`request_in_flight`).
    /// Reads keep their own keys.
    ///
    /// `check` runs in that slot right before the write is sent; what it
    /// refuses is not sent, and the error says so.
    async fn write(
        &self,
        method: &'static str,
        params: Value,
        check: impl FnOnce(&Path) -> Result<(), GuiError> + Send + 'static,
    ) -> Reply {
        let flight = self.take_flight(method.to_string(), method)?;
        let socket = self.socket.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _flight = flight;
            check(&socket).map_err(GuiError::not_sent)?;
            Ok(strata_client::call(&socket, method, params, Kind::Write)?)
        });
        match task.await {
            Err(join) => Err(GuiError::internal(format!(
                "the `{method}` request thread failed: {join}"
            ))),
            Ok(reply) => reply,
        }
    }

    /// `deps_approve`. The daemon shows the Touch ID / password prompt
    /// itself and moves nothing unless the human passes it.
    ///
    /// The prompt alone may wait 60 s, and a cold target installs
    /// dependencies first (minutes). The front end offers "Stop waiting",
    /// which detaches the modal; a second approve cannot be sent meanwhile.
    pub async fn deps_approve(
        &self,
        proposal: u64,
        sessions: Option<Vec<String>>,
        allow_cwd_holders: bool,
    ) -> Reply {
        let params = approve_params(proposal, sessions, allow_cwd_holders)?;
        self.write(APPROVE, params, |_| Ok(())).await
    }

    /// The plain global gc (gui.md §5.5, D11), as `git-strata gc` sends it:
    /// old base generations and deps sets go to the trash, then the trash
    /// that nothing names goes to the purge queue. The daemon deletes that
    /// queue in the background after it has answered.
    ///
    /// Not sent while the outcome of a publish or push is unknown or still to
    /// come. The window turns its button off for that too, but from its last
    /// poll.
    pub async fn gc(&self) -> Reply {
        let deadline = self
            .deadline_override
            .unwrap_or_else(|| Read::DaemonStatus.deadline());
        self.write(GC, gc_params(), move |socket| {
            outcomes_known(socket, deadline)
        })
        .await
    }
}

/// The requests that publish or push.
const PUBLISHING: [&str; 4] = ["publish", "publish_execute", "push", "chain_resolve"];

/// Refuses while the outcome of a publish or push is unknown: a gc could
/// remove what still shows how it ended, and the daemon itself would run
/// one. While one runs its outcome is still to come, and a gc that waits for
/// its repo would go on right after it broke off. It asks for a new status,
/// and one that cannot be read, or that does not say all this, refuses too.
/// A publish that begins after this answer is not seen; only the daemon
/// could close that gap.
fn outcomes_known(socket: &Path, deadline: Duration) -> Result<(), GuiError> {
    let read = Read::DaemonStatus;
    let status =
        strata_client::call_within(socket, read.method(), read.params(), Kind::Read, deadline)?;
    let refuse = |message: &str, detail| Err(GuiError::new(Code::Busy, message, detail));
    // `catch_up` is null when the daemon could not read its store, which is
    // where the unknown publishes are.
    let read_store = status.get("catch_up").is_none_or(|c| !c.is_null());
    let (Some(warnings), Some(inflight), true) = (
        status["warnings"].as_array(),
        status["inflight"].as_array(),
        read_store,
    ) else {
        return refuse(
            "the daemon does not say whether the outcome of a publish or push is unknown",
            json!({ "reason": "unsure" }),
        );
    };
    if inflight.iter().any(|r| r["method"] == GC) {
        return refuse("another gc is running", json!({ "reason": "gc_running" }));
    }
    let named = |kind: &str, field: &str| -> Vec<Value> {
        let of_kind = warnings.iter().filter_map(|w| w.get(kind));
        of_kind.map(|w| w[field].clone()).collect()
    };
    let publishes = named("UnknownPublish", "id");
    let pushes = named("UnknownPush", "repo");
    if !(publishes.is_empty() && pushes.is_empty()) {
        return refuse(
            "the outcome of a publish or push is unknown",
            json!({ "reason": "unknown_outcome", "publishes": publishes, "pushes": pushes }),
        );
    }
    if inflight
        .iter()
        .any(|r| PUBLISHING.iter().any(|m| r["method"] == *m))
    {
        return refuse(
            "a publish or push is running",
            json!({ "reason": "publishing" }),
        );
    }
    // A restart between the last poll and the click can change what the
    // daemon supports. Older versions delete before they answer.
    strata_client::require_feature(&status, "gc.purge")?;
    Ok(())
}

/// The params of [`Daemon::gc`], exactly as sent. Never `purge_now`: that
/// also deletes trash younger than an hour, which only the CLI offers.
pub fn gc_params() -> Value {
    json!({ "repo": null, "store": false })
}

impl Daemon {
    /// `du{refresh:false, cancel:true}` (feature `du.cancel`): give up the
    /// size scan in flight. Still `Kind::Read`: the daemon lists `du` as a
    /// read-only method, and a cancel only drops cache work the next read
    /// would redo. The reply is the usual `du` report plus `cancel`.
    /// Callers check the feature first; an older daemon refuses the field.
    pub async fn du_cancel(&self) -> Reply {
        let flight = self.take_flight(DU_CANCEL.to_string(), "du")?;
        let socket = self.socket.clone();
        let deadline = self
            .deadline_override
            .unwrap_or_else(|| Read::Du.deadline());
        // The deadline bounds the socket call itself, so the flight slot
        // is released when it passes even if the peer never replies;
        // otherwise every later Cancel would answer `request_in_flight`.
        let task = tokio::task::spawn_blocking(move || {
            let _flight = flight;
            strata_client::call_within(&socket, "du", du_cancel_params(), Kind::Read, deadline)
        });
        match task.await {
            Err(join) => Err(GuiError::internal(format!(
                "the `du` cancel request thread failed: {join}"
            ))),
            Ok(reply) => reply.map_err(GuiError::from),
        }
    }
}

/// The params of [`Daemon::du_cancel`], exactly as sent.
pub fn du_cancel_params() -> Value {
    json!({ "refresh": false, "cancel": true })
}

const DU_CANCEL: &str = "du:cancel";
const APPROVE: &str = "deps_approve";
const GC: &str = "gc";

/// The request carried `chains` and the daemon refused it as an unknown
/// param: RPC `Failed` (cli D7 maps it to `InvalidInput` with
/// `detail.rpc == "Failed"`) whose message names the field.
fn predates_chains(params: &Value, e: &strata_types::StrataError) -> bool {
    params.get("chains").is_some()
        && e.detail
            .as_ref()
            .and_then(|d| d.get("rpc"))
            .and_then(Value::as_str)
            == Some("Failed")
        && e.message.contains("unknown field `chains`")
}

#[cfg(test)]
#[path = "daemon_tray_tests.rs"]
mod tray_tests;
