//! Admission fence and lease for a graceful daemon shutdown.

use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::{Value, json};
use strata_types::{Code, RepoName, SessionId, StrataError, serde_rfc3339};

use crate::Result;
use crate::handlers::published_by;
use crate::locks::BackgroundHolder;
use crate::rpc::{DrainParams, DrainThen, Params, Request};
use crate::stages::Subject;

#[path = "dispatcher.rs"]
mod dispatcher;
#[cfg(test)]
#[path = "../tests/unit/stop_flag.rs"]
mod stop_flag_tests;

const DEFAULT_TTL_S: u32 = 120;
const MAX_TTL_S: u32 = 600;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Queued,
    Confirming,
    Locked,
    Running,
}

#[derive(Clone, Serialize)]
pub(crate) struct Inflight {
    method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<RepoName>,
    phase: Phase,
    #[serde(with = "serde_rfc3339")]
    started_at: SystemTime,
    // A legacy lease permits its own controls, sync checks, dry-run GC and
    // flow lock heartbeats.
    // Handover still counts these methods from dispatch to return.
    #[serde(skip)]
    blocks_lease: bool,
    /// Excludes publish, push and other gc writes until this request ends.
    #[serde(skip)]
    guarded_gc: bool,
    /// [`user_work`]: background moves give way to this request.
    #[serde(skip)]
    user_work: bool,
    /// [`published_by`]: these stay where they are until it is done.
    #[serde(skip)]
    publishes: Vec<Checkout>,
    /// The connection the request came in on (`None` for direct callers; a
    /// replayed parked frame keeps its connection, which `take_parked`
    /// re-registers).
    #[serde(skip)]
    conn: Option<u64>,
    /// The stop flag of a cancelable request (`Method::cancelable`).
    #[serde(skip)]
    cancel: Option<strata_search::Cancel>,
    /// `daemon.request_stop`: the client of a cancelable request is gone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    orphaned: bool,
    /// `daemon.request_stop`: an orphaned request was told to stop because
    /// a drain or shutdown waits on it. It stays a blocker until it returns.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stopping: bool,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShutdownMode {
    Stop,
    Restart,
    Hold,
    Sigterm,
}

impl ShutdownMode {
    pub(crate) fn exit_code(self) -> u8 {
        match self {
            Self::Restart => 75,
            Self::Stop | Self::Hold | Self::Sigterm => 0,
        }
    }
}

/// The soft phase of an upgrade (`drain {prepare: true}`): background
/// passes yield and new ones wait, while writes are still admitted. It has
/// its own TTL, so a crashed app never leaves the daemon yielding.
struct Prepare {
    deadline: Instant,
    expires_at: SystemTime,
}

impl Prepare {
    fn expired(&self) -> bool {
        Instant::now() >= self.deadline || SystemTime::now() >= self.expires_at
    }
}

struct Lease {
    id: String,
    // The wall clock includes time asleep on macOS. The monotonic
    // deadline also bounds the lease if the wall clock moves backwards.
    deadline: Instant,
    expires_at: SystemTime,
    then: Option<DrainThen>,
    /// Taken or renewed during a soft-phase prepare (`daemon.drain_prepare`),
    /// i.e. by an upgrade flow. Only such a lease, or one sealed to restart
    /// or hold, refuses writes as `Busy upgrading`; a plain lease keeps the
    /// `Busy draining` refusal released clients (0.3.3) know for it.
    upgrade: bool,
}

impl Lease {
    fn renew(&mut self, ttl: Duration) {
        self.deadline = Instant::now() + ttl;
        self.expires_at = SystemTime::now() + ttl;
    }

    fn expired(&self) -> bool {
        self.then.is_none()
            && (Instant::now() >= self.deadline || SystemTime::now() >= self.expires_at)
    }

    fn status(&self) -> Value {
        json!({
            "lease_id": self.id,
            "expires_at": self.then.is_none().then(|| serde_rfc3339::format(&self.expires_at).ok()).flatten(),
            "sealed": self.then.is_some(),
            "then": self.then,
        })
    }
}

#[derive(Default)]
struct State {
    lease: Option<Lease>,
    prepare: Option<Prepare>,
    parking: Option<dispatcher::Parking>,
    connections: BTreeMap<u64, UnixStream>,
    inflight: BTreeMap<u64, Inflight>,
    next: u64,
    // A pass counts from admission through completion, including periods
    // between lock acquisitions or while a child process runs. Each pass
    // is named so a blocked drain can say what it waits on.
    background: BTreeMap<u64, Pass>,
    // One flag per live background pass that asked for one
    // (`Background::yield_flag`), true while a drain is requested.
    yield_flags: Vec<Weak<AtomicBool>>,
    moves: Vec<Move>,
    closing: bool,
    terminal_upgrade: Option<StrataError>,
    shutdown: Option<ShutdownMode>,
    // Generation-bound streams still refusing frames. Terminal stop waits for
    // them before it closes read halves (CR r2 #3).
    refusing: usize,
}

type Checkout = (SessionId, RepoName);

/// The flag of a live background move ([`Background::move_flag`]).
struct Move {
    flag: Weak<AtomicBool>,
    stopped_by: StoppedBy,
}

/// Which requests stop a background move as they come in, even if they need none
/// of its locks.
pub(crate) enum StoppedBy {
    /// Every publish and sync. One that waits for a human counts only if it
    /// publishes this checkout, which must not move until the publish is over.
    UserWork(Option<Checkout>),
    /// A publish of this checkout.
    OwnPublish(Checkout),
    Nothing,
}

/// One admitted background pass: what it is and since when.
#[derive(Clone, Copy)]
pub(crate) struct Pass {
    pub(crate) name: &'static str,
    pub(crate) started_at: SystemTime,
}

/// How many blockers a seal refusal or `daemon_status.seal_check` lists.
const BLOCKERS_MAX: usize = 20;

/// One thing the seal waits on. The seal and `daemon_status.seal_check`
/// build this list from the same inputs, so `idle` in the status means the
/// seal would pass at that instant.
#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Blocker {
    /// A write request that blocks the lease.
    Request(Inflight),
    /// A named background pass (`Drain::background`).
    BackgroundPass {
        name: &'static str,
        #[serde(with = "serde_rfc3339")]
        started_at: SystemTime,
    },
    /// A repo lock held by background work. `configured` is false for a
    /// repo a config reload removed, which `holds` leaves out.
    RepoLock {
        repo: RepoName,
        method: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(with = "serde_rfc3339")]
        since: SystemTime,
        configured: bool,
    },
    /// A session queue place held by background work.
    SessionQueue {
        session: SessionId,
        method: String,
        #[serde(with = "serde_rfc3339")]
        since: SystemTime,
    },
}

/// The seal's answer: idle, or the (capped) list of what is not.
#[derive(Clone, Serialize)]
pub(crate) struct SealCheck {
    pub(crate) idle: bool,
    pub(crate) blockers: Vec<Blocker>,
    /// Blockers beyond [`BLOCKERS_MAX`] that are not listed.
    pub(crate) more: usize,
}

impl State {
    /// The blockers that live in the drain's own state: lease-blocking
    /// requests and named background passes. Lock holders come from `Locks`.
    /// `all_requests` also lists the rows a lease permits (handover
    /// parking waits for every request, the seal only for these).
    fn state_blockers(&self, all_requests: bool) -> Vec<Blocker> {
        let requests = self
            .inflight
            .values()
            .filter(|row| all_requests || row.blocks_lease)
            .cloned()
            .map(Blocker::Request);
        let passes = self.background.values().map(|p| Blocker::BackgroundPass {
            name: p.name,
            started_at: p.started_at,
        });
        requests.chain(passes).collect()
    }

    pub(crate) fn background_count(&self) -> usize {
        self.background.len()
    }

    fn expire(&mut self) {
        if self.lease.as_ref().is_some_and(Lease::expired) {
            self.lease = None;
        }
        if self.prepare.as_ref().is_some_and(Prepare::expired) {
            self.prepare = None;
        }
        self.sync_yield();
    }

    /// A lease (unsealed or sealed) or a soft-phase prepare exists, or
    /// handover parking holds.
    fn drain_requested(&self) -> bool {
        self.lease.is_some()
            || self.prepare.is_some()
            || self.parking.as_ref().is_some_and(|p| p.holding())
    }

    /// The daemon waits for its background work to end, for a drain or for good.
    fn winding_down(&self) -> bool {
        self.closing || self.drain_requested()
    }

    /// `daemon.request_stop`: mark cancelable requests whose client has
    /// closed its connection as orphaned, and tell an orphaned one to stop
    /// once a drain or shutdown waits for the daemon to be idle. Requests
    /// with a live (or half-closed) client and every write are left alone,
    /// and a stopped row stays until its thread returns.
    fn probe_orphans(&mut self) {
        let stop = self.winding_down();
        let connections = &self.connections;
        for row in self.inflight.values_mut() {
            let Some(cancel) = &row.cancel else { continue };
            if !row.orphaned
                && row
                    .conn
                    .and_then(|id| connections.get(&id))
                    .is_some_and(peer_gone)
            {
                row.orphaned = true;
                row.log("client gone; the request runs on until a drain waits");
            }
            if row.orphaned && stop && !row.stopping {
                cancel.cancel();
                row.stopping = true;
                row.log("stopping: a drain or shutdown waits and its client is gone");
            }
        }
    }

    /// Brings every live yield flag in line with [`State::drain_requested`]
    /// and forgets the flags of finished passes. Called wherever a lease or
    /// the parking state changes.
    fn sync_yield(&mut self) {
        let requested = self.drain_requested();
        self.yield_flags.retain(|flag| match flag.upgrade() {
            Some(flag) => {
                flag.store(requested, Ordering::SeqCst);
                true
            }
            None => false,
        });
        self.stop_moves();
    }

    /// Forgets the flags of finished moves and raises that of every live one that
    /// has to stop by now. It stays up: that move starts over, so there is nothing
    /// to resume. Called wherever one of [`State::stops`]' reasons may have come up.
    fn stop_moves(&mut self) {
        self.moves.retain(|m| m.flag.strong_count() > 0);
        for m in &self.moves {
            if let Some(flag) = m.flag.upgrade()
                && self.stops(&m.stopped_by)
            {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    fn stops(&self, by: &StoppedBy) -> bool {
        let requests = match by {
            StoppedBy::UserWork(own) => {
                self.user_work() || own.as_ref().is_some_and(|c| self.publishes(c))
            }
            StoppedBy::OwnPublish(own) => self.publishes(own),
            StoppedBy::Nothing => false,
        };
        requests || self.winding_down()
    }

    /// A publish or a sync runs. One that waits for a human's confirmation
    /// does not count.
    fn user_work(&self) -> bool {
        self.inflight
            .values()
            .any(|row| row.user_work && !matches!(row.phase, Phase::Confirming))
    }

    /// A publish of `checkout` is under way. Its checkpoint names the base that it
    /// was made on, so after a move it would be refused, and the human would have
    /// confirmed it in vain.
    fn publishes(&self, checkout: &Checkout) -> bool {
        let mut rows = self.inflight.values();
        rows.any(|row| row.publishes.contains(checkout))
    }

    /// Check and register under the same mutex. A request waiting for a
    /// confirmation still has an outstanding outcome. Dry runs never count.
    fn check_gc(&self, method: &str, guarded: bool) -> Result<()> {
        let publishes =
            |m: &str| matches!(m, "publish" | "publish_execute" | "push" | "chain_resolve");
        let collecting = || refusal(Code::Busy, "gc_running", "garbage collection is running");
        if guarded {
            if self
                .inflight
                .values()
                .any(|r| r.method == "gc" && r.blocks_lease)
            {
                return Err(collecting());
            }
            if self.inflight.values().any(|r| publishes(r.method)) {
                return Err(refusal(
                    Code::Busy,
                    "publishing",
                    "a publish or push is running",
                ));
            }
        } else if (method == "gc" || publishes(method))
            && self.inflight.values().any(|r| r.guarded_gc)
        {
            return Err(collecting());
        }
        Ok(())
    }
}

/// The requests a background move gives way to, whatever repo it moves: they
/// publish a checkout or bring it to main, and both compete with the move for
/// the disk, on which clones slow each other down.
fn user_work(params: &Params) -> bool {
    match params {
        Params::Sync(p) => !p.check,
        Params::Publish(_)
        | Params::PublishPlan(_)
        | Params::PublishPrepare(_)
        | Params::PublishExecute(_)
        | Params::Push(_) => true,
        _ => false,
    }
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    replay: Condvar,
}

/// Every admission and seal uses the same mutex. Guards never hold it
/// while a request or scheduler runs.
#[derive(Clone, Default)]
pub(crate) struct Drain {
    inner: Arc<Inner>,
}

impl Drain {
    fn state(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn admit(
        &self,
        method: &'static str,
        session: Option<SessionId>,
        repo: Option<RepoName>,
    ) -> Result<Write> {
        #[cfg(any(test, feature = "test-seams"))]
        crate::rpc::admission_audit::check();
        let mut state = self.state();
        state.expire();
        if let Some(parking) = state.parking.as_ref().filter(|p| p.holding()) {
            return Err(parking.refusal());
        }
        self.admit_locked(
            &mut state,
            method,
            session,
            repo,
            true,
            Admission::default(),
        )
    }

    fn admit_locked(
        &self,
        state: &mut State,
        method: &'static str,
        session: Option<SessionId>,
        repo: Option<RepoName>,
        blocks_lease: bool,
        options: Admission,
    ) -> Result<Write> {
        if blocks_lease && let Some(lease) = &state.lease {
            return Err(lease_refusal(lease));
        }
        if blocks_lease && state.closing {
            return Err(shutting_down());
        }
        if blocks_lease {
            state.check_gc(method, options.guarded_gc)?;
        }
        let id = state.next;
        state.next += 1;
        let cancel = options.cancelable.then(strata_search::Cancel::new);
        state.inflight.insert(
            id,
            Inflight {
                method,
                session,
                repo,
                phase: Phase::Running,
                started_at: SystemTime::now(),
                blocks_lease,
                guarded_gc: options.guarded_gc,
                user_work: false,
                publishes: Vec::new(),
                conn: options.conn,
                cancel: cancel.clone(),
                orphaned: false,
                stopping: false,
            },
        );
        Ok(Write {
            drain: self.clone(),
            id,
            blocks_lease,
            cancel,
        })
    }

    // The connection dispatcher calls this while still holding the mutex
    // that decided whether to park. Direct handler callers have no stream
    // to retain and receive the same pre-dispatch refusal as overflow.
    fn admit_request_locked(
        &self,
        state: &mut State,
        req: &Request,
        conn: Option<u64>,
    ) -> Result<Option<Write>> {
        if !req.method.may_admit() {
            return Ok(None);
        }
        if let Some(error) = &state.terminal_upgrade {
            return Err(error.clone());
        }
        if let Some(parking) = state.parking.as_ref().filter(|p| p.holding()) {
            return Err(parking.refusal());
        }
        state.expire();
        let blocks_lease = match &req.params {
            Params::Drain(_) => false,
            Params::Sync(p) => !p.check,
            Params::Gc(p) => !p.dry_run,
            Params::PublishPlan(_) => state.lease.is_none(),
            // A heartbeat stays in memory unless it changes ttl_s. Without it
            // a drain longer than the lease gives the lock to another run.
            Params::FlowLock(p) => p.op != "renew" || p.ttl_s.is_some(),
            _ => true,
        };
        let write = self.admit_locked(
            state,
            req.method.name(),
            crate::handlers::session_of(&req.params),
            crate::handlers::repo_of(&req.params),
            blocks_lease,
            Admission {
                conn,
                cancelable: req.method.cancelable(),
                guarded_gc: matches!(&req.params, Params::Gc(p) if p.guarded && !p.dry_run),
            },
        )?;
        if let Some(row) = state.inflight.get_mut(&write.id) {
            row.user_work = user_work(&req.params);
            row.publishes = published_by(&req.params);
        }
        state.stop_moves();
        Ok(Some(write))
    }

    pub(crate) fn admit_request(&self, req: &Request) -> Result<Option<Write>> {
        self.admit_request_locked(&mut self.state(), req, None)
    }

    /// Admits one background pass named `name` (a stable snake_case label).
    pub(crate) fn background(&self, name: &'static str) -> Option<Background> {
        let mut state = self.state();
        state.expire();
        // A soft-phase prepare also holds new passes back: they would only
        // yield at their first boundary.
        if state.winding_down() {
            return None;
        }
        state.next += 1;
        let id = state.next;
        state.background.insert(
            id,
            Pass {
                name,
                started_at: SystemTime::now(),
            },
        );
        Some(Background(self.clone(), id))
    }

    /// The one idle test. `holders` lists the background lock holders and
    /// `configured` says whether a repo is still in the config; both run
    /// under the drain mutex, like the seal always did.
    fn seal_check_locked(
        state: &State,
        holders: impl FnOnce() -> Vec<BackgroundHolder>,
        configured: impl Fn(&RepoName) -> bool,
    ) -> SealCheck {
        let mut blockers = state.state_blockers(false);
        for h in holders() {
            blockers.push(match h.repo {
                Some(repo) => Blocker::RepoLock {
                    configured: configured(&repo),
                    repo,
                    method: h.method,
                    session: h.session,
                    since: h.since,
                },
                None => match h.session {
                    Some(session) => Blocker::SessionQueue {
                        session,
                        method: h.method,
                        since: h.since,
                    },
                    None => continue,
                },
            });
        }
        let idle = blockers.is_empty();
        let more = blockers.len().saturating_sub(BLOCKERS_MAX);
        blockers.truncate(BLOCKERS_MAX);
        SealCheck {
            idle,
            blockers,
            more,
        }
    }

    /// True while a drain lease (unsealed or sealed) exists or handover
    /// parking holds: background work should stop at its next safe boundary
    /// and leave what remains queued.
    pub(crate) fn drain_requested(&self) -> bool {
        let mut state = self.state();
        state.expire();
        state.drain_requested()
    }

    /// What `daemon_status.seal_check` reports.
    pub(crate) fn seal_check(
        &self,
        holders: impl FnOnce() -> Vec<BackgroundHolder>,
        configured: impl Fn(&RepoName) -> bool,
    ) -> SealCheck {
        let mut state = self.state();
        state.expire();
        state.probe_orphans();
        Self::seal_check_locked(&state, holders, configured)
    }

    pub(crate) fn command(
        &self,
        params: &DrainParams,
        holders: impl FnOnce() -> Vec<BackgroundHolder>,
        configured: impl Fn(&RepoName) -> bool,
    ) -> Result<(Value, bool)> {
        let mut state = self.state();
        state.expire();
        state.probe_orphans();
        match params {
            DrainParams::Prepare { prepare, ttl_s } => {
                if !prepare {
                    state.prepare = None;
                    state.sync_yield();
                    return Ok((json!({ "preparing": false }), false));
                }
                if state.closing {
                    return Err(shutting_down());
                }
                let ttl =
                    Duration::from_secs(u64::from(ttl_s.unwrap_or(DEFAULT_TTL_S).min(MAX_TTL_S)));
                let prepare = state.prepare.insert(Prepare {
                    deadline: Instant::now() + ttl,
                    expires_at: SystemTime::now() + ttl,
                });
                let expires_at = serde_rfc3339::format(&prepare.expires_at).ok();
                // Every running pass is asked to stop at its next safe boundary,
                // and every orphaned search request to stop now.
                state.sync_yield();
                state.probe_orphans();
                let check = Self::seal_check_locked(&state, holders, configured);
                Ok((
                    json!({ "preparing": true, "expires_at": expires_at, "seal_check": check }),
                    false,
                ))
            }
            DrainParams::Lease {
                on,
                ttl_s,
                lease_id,
            } => {
                if let Some(id) = lease_id
                    && state.lease.as_ref().is_none_or(|lease| lease.id != *id)
                {
                    return Err(lease_lost());
                }
                if *on && lease_id.is_none() && state.lease.is_some() {
                    return Err(draining());
                }
                if let Some(lease) = &state.lease
                    && let Some(then) = lease.then
                {
                    if then != DrainThen::Hold {
                        return Err(sealed());
                    }
                    if *on {
                        return Ok((json!({ "lease_id": lease.id }), false));
                    }
                    if lease_id.is_none() {
                        return Err(lease_lost());
                    }
                }
                if state.closing {
                    return Err(shutting_down());
                }
                if !on {
                    state.lease = None;
                    state.sync_yield();
                    return Ok((json!({}), false));
                }
                let preparing = state.prepare.is_some();
                let lease = state.lease.get_or_insert_with(|| Lease {
                    id: random_id(),
                    deadline: Instant::now(),
                    expires_at: SystemTime::now(),
                    then: None,
                    upgrade: false,
                });
                lease.upgrade |= preparing;
                lease.renew(Duration::from_secs(u64::from(
                    ttl_s.unwrap_or(DEFAULT_TTL_S).min(MAX_TTL_S),
                )));
                let reply = json!({ "lease_id": lease.id });
                // Every running pass is asked to stop at its next safe boundary,
                // and every orphaned search request to stop now.
                state.sync_yield();
                state.probe_orphans();
                Ok((reply, false))
            }
            DrainParams::Seal { lease_id, then, .. } => {
                let lease = state
                    .lease
                    .as_ref()
                    .filter(|l| l.id == *lease_id)
                    .ok_or_else(lease_lost)?;
                // A hold may be turned into a restart once, so the updater can
                // replace the bundle while this process keeps running from the
                // old inode and then end it with exit 75 (`daemon.hold_exit`).
                // Any other second seal is refused as before.
                let upgrade = lease.then == Some(DrainThen::Hold) && *then == DrainThen::Restart;
                if lease.then.is_some() && !upgrade {
                    return Err(sealed());
                }
                if state.closing {
                    return Err(shutting_down());
                }
                let check = Self::seal_check_locked(&state, holders, configured);
                if !check.idle {
                    return Err(not_idle(&check));
                }
                state
                    .lease
                    .as_mut()
                    .expect("checked under the same lock")
                    .then = Some(*then);
                Ok((json!({ "lease_id": lease_id }), *then != DrainThen::Hold))
            }
        }
    }

    /// `daemon_status.drain_prepare`: null, or when the soft phase ends.
    pub(crate) fn prepare_status(&self) -> Value {
        let mut state = self.state();
        state.expire();
        state.prepare.as_ref().map_or(
            Value::Null,
            |p| json!({ "expires_at": serde_rfc3339::format(&p.expires_at).ok() }),
        )
    }

    pub(crate) fn status(&self) -> (Value, Value, Value) {
        let mut state = self.state();
        state.expire();
        state.probe_orphans();
        let inflight: Vec<_> = state
            .inflight
            .values()
            .filter(|row| row.blocks_lease)
            .collect();
        let handover = state.parking.as_ref().map(|p| p.status(&state));
        (
            state.lease.as_ref().map_or(Value::Null, Lease::status),
            json!(inflight),
            json!(handover),
        )
    }

    /// The accept loop calls this before shutting down the operation queues.
    /// Once it chooses a mode, a late request cannot change it.
    pub(crate) fn finish_serving(&self, poisoned: bool) -> Option<ShutdownMode> {
        // A stop during H2 first gives O's parked frames their disposition.
        // Once this returns with the mutex held all streams are registered.
        let mut state = self.stop_parking(poisoned);
        state.shutdown = match state.lease.as_ref().and_then(|l| l.then) {
            Some(DrainThen::Stop) => Some(ShutdownMode::Stop),
            Some(DrainThen::Restart) => Some(ShutdownMode::Restart),
            Some(DrainThen::Hold) if !poisoned => Some(ShutdownMode::Hold),
            _ if poisoned => None,
            _ => Some(ShutdownMode::Sigterm),
        };
        state.shutdown
    }

    pub(crate) fn shutdown_mode(&self) -> Option<ShutdownMode> {
        self.state().shutdown
    }

    /// Whether serving ended during H2. Its stop already waited for admitted
    /// work and terminal refusals, like a sealed lease.
    pub(crate) fn stopped_handover(&self) -> bool {
        self.state().terminal_upgrade.is_some()
    }
}

/// Properties fixed at dispatch, including for replayed parked requests.
#[derive(Clone, Copy, Default)]
struct Admission {
    conn: Option<u64>,
    cancelable: bool,
    guarded_gc: bool,
}

pub(crate) struct Write {
    drain: Drain,
    id: u64,
    blocks_lease: bool,
    cancel: Option<strata_search::Cancel>,
}

impl Write {
    /// The stop flag of a cancelable request.
    pub(crate) fn cancel(&self) -> Option<&strata_search::Cancel> {
        self.cancel.as_ref()
    }

    /// A preview admitted during a cold lease can still use cached refs.
    /// Its permission is fixed at dispatch for the whole preview.
    pub(crate) fn check_ref_refresh(&self) -> Result<()> {
        if self.blocks_lease {
            Ok(())
        } else {
            Err(draining())
        }
    }

    pub(crate) fn set_phase(&self, phase: Phase) -> Option<Phase> {
        let mut state = self.drain.state();
        let row = state.inflight.get_mut(&self.id)?;
        let before = std::mem::replace(&mut row.phase, phase);
        if matches!(before, Phase::Confirming) {
            // A move that started meanwhile gives way now.
            state.stop_moves();
        }
        Some(before)
    }

    pub(crate) fn set_session(&self, session: SessionId) {
        if let Some(row) = self.drain.state().inflight.get_mut(&self.id) {
            row.session = Some(session);
        }
    }

    pub(crate) fn set_repo(&self, repo: Option<RepoName>) {
        if let Some(row) = self.drain.state().inflight.get_mut(&self.id) {
            row.repo = repo;
        }
    }

    /// The session and repo the request's row names by now.
    pub(crate) fn subject(&self) -> Option<Subject> {
        self.drain
            .state()
            .inflight
            .get(&self.id)
            .map(|row| Subject {
                session: row.session.clone(),
                repo: row.repo.clone(),
            })
    }

    /// Whether the client closed its connection, so that nobody reads the
    /// reply. Never for a request that came without one.
    pub(crate) fn client_gone(&self) -> bool {
        let state = self.drain.state();
        let conn = state.inflight.get(&self.id).and_then(|row| row.conn);
        conn.and_then(|id| state.connections.get(&id))
            .is_some_and(peer_gone)
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        let mut state = self.drain.state();
        state.inflight.remove(&self.id);
        if state.terminal_upgrade.is_some() && state.inflight.is_empty() {
            self.drain.inner.replay.notify_all();
        }
    }
}

pub(crate) struct Background(Drain, u64);

impl Background {
    /// A pass polls this between units of work. It never kills a child or
    /// stops mid-write: it ends at a boundary and leaves the rest queued.
    pub(crate) fn should_yield(&self) -> bool {
        let mut state = self.0.state();
        state.expire();
        state.winding_down()
    }

    /// A flag for `locks::with_yield` / `strata_apfs::with_walk_stop`, so
    /// the cooperative lock yield also fires when a drain is requested. It
    /// is true while a drain is requested and false again after it ends.
    pub(crate) fn yield_flag(&self) -> Arc<AtomicBool> {
        let mut state = self.0.state();
        state.expire();
        let flag = Arc::new(AtomicBool::new(state.drain_requested()));
        state.yield_flags.push(Arc::downgrade(&flag));
        flag
    }

    /// A flag for one move: raised for good when what it is `stopped_by` comes
    /// in, a drain is requested or the daemon ends, and raised from the start
    /// while one of these goes on.
    pub(crate) fn move_flag(&self, stopped_by: StoppedBy) -> Arc<AtomicBool> {
        let mut state = self.0.state();
        state.expire();
        let flag = Arc::new(AtomicBool::new(state.stops(&stopped_by)));
        state.moves.push(Move {
            flag: Arc::downgrade(&flag),
            stopped_by,
        });
        flag
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.background.remove(&self.1);
        if state.terminal_upgrade.is_some() && state.background_count() == 0 {
            self.0.inner.replay.notify_all();
        }
    }
}

fn refusal(code: Code, reason: &str, message: &str) -> StrataError {
    StrataError::new(code, message).with_detail(json!({ "reason": reason }))
}

/// `not_idle` with the blockers, so a client can say what it waits on.
/// Older clients read only `reason`.
fn not_idle(check: &SealCheck) -> StrataError {
    StrataError::new(Code::Busy, "the daemon still has work in progress").with_detail(json!({
        "reason": "not_idle",
        "blockers": check.blockers,
        "more": check.more,
    }))
}

fn draining() -> StrataError {
    refusal(Code::Busy, "draining", "the daemon is draining")
}

/// A write refused while an upgrade lease exists. The request was not
/// started, so the CLI may send it again (`retry_safe`, the same refusal
/// handover parking gives). A lease sealed to stop says `draining`: that
/// daemon is not coming back on its own. So does an unsealed lease taken
/// outside a soft-phase prepare: that is the wire 0.3.3 shipped for it, and
/// nothing says an upgrade follows.
fn lease_refusal(lease: &Lease) -> StrataError {
    match lease.then {
        Some(DrainThen::Stop) => draining(),
        None if !lease.upgrade => draining(),
        then => StrataError::new(
            Code::Busy,
            "the daemon is upgrading; the request was not started",
        )
        .with_detail(json!({
            "reason": "upgrading",
            "retry_safe": true,
            "retry_after_ms": 500,
            "phase": if then.is_some() { "sealed" } else { "lease" },
        })),
    }
}

fn lease_lost() -> StrataError {
    refusal(
        Code::Busy,
        "lease_lost",
        "the drain lease is no longer current",
    )
}

fn sealed() -> StrataError {
    refusal(Code::InvalidInput, "sealed", "the drain lease is sealed")
}

pub(crate) fn shutting_down() -> StrataError {
    refusal(
        Code::ReadOnly,
        "shutting_down",
        "the daemon is shutting down",
    )
}

pub(crate) fn random_id() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: arc4random_buf writes exactly the length of this buffer.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    format!("{:032x}", u128::from_be_bytes(bytes))
}

impl Inflight {
    fn log(&self, what: &str) {
        let age_s = self.started_at.elapsed().map_or(0, |d| d.as_secs());
        // git-stratad installs no tracing subscriber, so a tracing event would
        // be dropped. stderr is what launchd writes to daemon.err.log, in the
        // same `git-stratad: ` form as the other alerts (`Options::alert`).
        eprintln!(
            "git-stratad: inflight {} (session {}, repo {}, {age_s}s): {what}",
            self.method,
            self.session.as_ref().map_or("-", |s| s.as_str()),
            self.repo.as_ref().map_or("-", |r| r.as_str()),
        );
    }
}

/// `daemon.request_stop`: the client end of `stream` is closed. A non-blocking
/// `poll` for writability reports `POLLHUP` (or an error) once this end can no
/// longer send; a client that only shut down its write side still reads.
/// The daemon's own `shutdown(Write)` (`Server::finish_connections`) also
/// reads as gone, so never probe after it while a row can exist that is
/// cancelable or asks [`Write::client_gone`]. Today that holds: it runs only
/// after a seal or a handover stop emptied `inflight`, and `stop_parking`
/// probes before any shutdown.
fn peer_gone(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one valid pollfd and a zero timeout.
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}
