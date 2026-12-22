//! Drained restart of the bundled daemon.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use serde_json::{Value, json};
use strata_types::{Code, StrataError};
use tauri::{Manager, WebviewWindow, ipc::Channel};

use crate::error::GuiError;
use crate::service::start_wait::{STARTING_CAP, StartWait};
use crate::service::{
    self, AGENT_LABEL, ServiceManager, launchctl, launchctl::Launchctl, plist_for_home, scope,
};
use crate::state::AppState;

use super::drain_wait::{self, DRAIN_WAIT, Precheck};
use super::exec::Operation;
use super::state::UpdateState;
use super::txn::DaemonIdentity;
use super::{Clock, UpdateFuture};

const DRAIN_FEATURE: &str = "daemon.drain";
const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const RENEW_INTERVAL: Duration = Duration::from_secs(30);
const RESTART_TIMEOUT: Duration = Duration::from_secs(150);

pub struct RestartBundle {
    /// stdout from `Operation::DaemonVersion` in the pinned updater runner.
    pub daemon_version_output: String,
    /// GitStrataStoreSchema from the installed bundle's Info.plist.
    pub store_schema: u32,
    /// On-disk CDHash of the bundled daemon, when `codesign` reports one.
    pub cdhash: Option<String>,
}

type InspectBundle = dyn Fn(&Path) -> Result<RestartBundle, GuiError> + Send + Sync;
type Progress<'a> = dyn FnMut(UpdateState) + Send + 'a;

/// The App manages one controller and routes the shared Cancel command here while draining.
pub struct RestartController {
    inspect_bundle: Arc<InspectBundle>,
    phase: Mutex<Option<Phase>>,
    /// A restart that ended [`UpdateState::PermissionPending`] or
    /// [`UpdateState::StartupPending`]: the next Restart finishes it instead
    /// of restarting again (in memory only; a relaunched App runs a normal
    /// restart).
    pending: Mutex<Option<PendingRestart>>,
}

/// What a pending restart waits for: launchd's process for this plist and
/// program serving `expected_version` (and, from a daemon that reports it,
/// the bundle's running-image hash).
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingRestart {
    expected_version: String,
    cdhash: Option<String>,
    /// What the daemon was last seen waiting on.
    state: UpdateState,
}

/// How a restart's wait for the new daemon ended without an error.
#[derive(Debug, PartialEq, Eq)]
enum Respawned {
    /// The new daemon serves the expected build.
    Serving,
    /// The wait ran out while launchd's new process (verified against the
    /// plist and program) waits on the volume-permission prompt or is still
    /// starting.
    Pending(UpdateState),
}

/// What the next Restart found for a [`PendingRestart`].
enum Pending {
    /// The process serves the expected build: the restart is done.
    Finished,
    /// It still waits on the permission prompt or is still starting, or the
    /// reads were inconclusive: keep it, the next click checks again.
    Waiting(UpdateState),
    /// Positive evidence it is gone or something else serves: run a normal
    /// restart.
    Gone,
}

/// launchd's job for this app's plist and program (Codex l2r2 #7).
enum OwnedJob {
    Running(u32),
    /// Loaded, between processes: right after access was allowed launchd
    /// can show the job without a PID before it respawns. Not absent: a
    /// pending restart waits through it.
    AwaitingPid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Draining,
    Cancelled,
    Sealing,
    Finishing,
}

enum DrainLease {
    Absent,
    Held(String),
    AcquisitionUncertain,
}

impl DrainLease {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Held(id) => Some(id),
            Self::Absent | Self::AcquisitionUncertain => None,
        }
    }
}

struct RestartObservation {
    previous: DaemonIdentity,
    expected_version: String,
    reregister: bool,
    cdhash: Option<String>,
    seal_error: Option<GuiError>,
    /// Counted from the seal.
    wait: StartWait,
}

struct BundleDecision {
    version: String,
    reregister: bool,
    cdhash: Option<String>,
}

struct RestartFlight<'a>(&'a Mutex<Option<Phase>>);

impl RestartFlight<'_> {
    fn cancelled(&self) -> bool {
        *self.0.lock().unwrap() == Some(Phase::Cancelled)
    }

    fn begin_seal(&self) -> bool {
        let mut phase = self.0.lock().unwrap();
        if *phase == Some(Phase::Cancelled) {
            return false;
        }
        *phase = Some(Phase::Sealing);
        true
    }

    fn retry_drain(&self) {
        *self.0.lock().unwrap() = Some(Phase::Draining);
    }

    fn finish_drain(&self) -> bool {
        let mut phase = self.0.lock().unwrap();
        let cancelled = *phase == Some(Phase::Cancelled);
        *phase = Some(Phase::Finishing);
        cancelled
    }
}

impl Drop for RestartFlight<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}

impl RestartController {
    /// `inspect_bundle` receives only the verified login home. The inspector runs
    /// the fixed `--version` operation and reads metadata for the same bundle.
    pub fn new(
        inspect_bundle: impl Fn(&Path) -> Result<RestartBundle, GuiError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inspect_bundle: Arc::new(inspect_bundle),
            phase: Mutex::new(None),
            pending: Mutex::new(None),
        }
    }

    /// Whether a pending restart waits for its Finish click. The
    /// window reads it so **Finish restart** stays reachable after the
    /// dialog is closed (Codex l2r1 #9).
    pub fn finish_pending(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }

    /// Returns true when this restart accepted Cancel. A seal in flight or a
    /// sealed restart must be observed through its terminal progress event.
    pub fn request_cancel(&self) -> bool {
        let mut phase = self.phase.lock().unwrap();
        if matches!(*phase, Some(Phase::Draining | Phase::Cancelled)) {
            *phase = Some(Phase::Cancelled);
            return true;
        }
        false
    }

    fn begin(&self) -> Result<RestartFlight<'_>, GuiError> {
        let mut phase = self.phase.lock().unwrap();
        if phase.is_some() {
            return Err(failure(
                Code::Busy,
                "restart_in_flight",
                "A daemon restart is already in progress",
            ));
        }
        *phase = Some(Phase::Draining);
        Ok(RestartFlight(&self.phase))
    }

    async fn run(
        &self,
        target: &RestartTarget,
        acknowledgement: Option<u32>,
        clock: &dyn Clock,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        let flight = self.begin()?;
        // A restart that ended pending: once access is allowed or the daemon
        // has started, this click finishes it (no second restart). Asking
        // again before that is harmless.
        let pending = self.pending.lock().unwrap().clone();
        if let Some(pending) = pending {
            match pending_state(target, &pending).await {
                Pending::Finished => {
                    *self.pending.lock().unwrap() = None;
                    progress(UpdateState::Done);
                    return Ok(());
                }
                Pending::Waiting(state) => {
                    *self.pending.lock().unwrap() = Some(PendingRestart {
                        state: state.clone(),
                        ..pending
                    });
                    progress(state);
                    return Ok(());
                }
                Pending::Gone => *self.pending.lock().unwrap() = None,
            }
        }
        let mut lease = DrainLease::Absent;
        let mut last_progress = None;
        let seal = self
            .drain_and_seal(
                target,
                acknowledgement,
                clock,
                &flight,
                &mut |state| {
                    last_progress = Some(state.clone());
                    progress(state);
                },
                &mut lease,
            )
            .await;
        let observation = match seal {
            Ok(Some(observation)) => observation,
            unsealed => {
                let cancelled = flight.finish_drain();
                let drain_error = unsealed.err();
                let released = match lease {
                    DrainLease::AcquisitionUncertain => {
                        // A lost acquisition reply leaves no lease ID to release.
                        if !matches!(last_progress, Some(UpdateState::Draining { .. })) {
                            progress(UpdateState::draining_empty());
                        }
                        return Err(GuiError::new(
                            Code::Unknown,
                            "Drain cleanup is uncertain. The daemon may still refuse writes until the lease expires (up to 120 seconds).",
                            json!({"reason":"drain_release_unconfirmed", "acquire_error": drain_error}),
                        ));
                    }
                    DrainLease::Held(id) => {
                        let released = target.release(id.clone()).await;
                        if !cancelled
                            && released
                                .as_ref()
                                .is_err_and(|error| error.code == Code::Unknown.as_str())
                        {
                            // A same-ID release can only remove that lease. A
                            // lease_lost reply confirms it is already gone.
                            target.release(id).await
                        } else {
                            released
                        }
                    }
                    DrainLease::Absent => Ok(()),
                };
                let refusal = drain_error
                    .filter(|error| !cancelled || error.reason() == Some("unexpected_lease"));
                if let Err(release_error) = released {
                    // Keep the operation in Draining so the UI shows the
                    // cleanup error and ends any expected restart window.
                    if !matches!(last_progress, Some(UpdateState::Draining { .. })) {
                        progress(UpdateState::draining_empty());
                    }
                    let message = "Could not confirm that the drain lease was released. The daemon may still refuse writes.";
                    let message = match &refusal {
                        Some(error) => format!("{message} {}", error.message),
                        None => message.to_owned(),
                    };
                    return Err(GuiError::new(
                        Code::Unknown,
                        message,
                        json!({
                            "reason": "drain_release_unconfirmed",
                            "refusal": refusal,
                            "release_error": release_error,
                        }),
                    ));
                }
                if let Some(error) = refusal {
                    if last_progress.is_some() {
                        progress(UpdateState::Idle);
                    }
                    return Err(error);
                }
                progress(UpdateState::Cancelled);
                return Ok(());
            }
        };

        let waited = if observation.reregister {
            reregister_and_wait(target, &observation, clock, progress).await
        } else {
            wait_for_respawn(target, &observation, clock, progress).await
        };
        match waited {
            Ok(Respawned::Pending(state)) => {
                // Bounded (Codex r3 #4): no stamp; the next Restart finishes.
                *self.pending.lock().unwrap() = Some(PendingRestart {
                    expected_version: observation.expected_version.clone(),
                    cdhash: observation.cdhash.clone(),
                    state: state.clone(),
                });
                progress(state);
                Ok(())
            }
            Ok(Respawned::Serving) => {
                super::registration::record_serving(
                    &target.login_home,
                    &super::registration::RegistrationStamp::from_bundle(
                        &observation.expected_version,
                        observation.cdhash.clone(),
                    ),
                    &target.program,
                    target.service.as_ref(),
                );
                progress(UpdateState::Done);
                Ok(())
            }
            Err(error) => {
                progress(UpdateState::DaemonFailed {
                    reason: error.reason().unwrap_or("restart_failed").into(),
                });
                Err(observation.seal_error.unwrap_or(error))
            }
        }
    }

    /// Soft phase first when the daemon has it (slice 10d), then the lease
    /// and seal. The soft phase ends here unless the seal went out (then
    /// the daemon exits with it); its 120 s TTL covers a crashed app.
    async fn drain_and_seal(
        &self,
        target: &RestartTarget,
        acknowledgement: Option<u32>,
        clock: &dyn Clock,
        flight: &RestartFlight<'_>,
        progress: &mut Progress<'_>,
        lease: &mut DrainLease,
    ) -> Result<Option<RestartObservation>, GuiError> {
        let mut prepared = false;
        let result = self
            .drain_and_seal_inner(
                target,
                acknowledgement,
                clock,
                flight,
                progress,
                lease,
                &mut prepared,
            )
            .await;
        if prepared && !matches!(result, Ok(Some(_))) {
            target.end_prepare().await;
        }
        result
    }

    /// The soft phase: background passes yield while writes still run,
    /// until the daemon's seal check is idle (`Ok(Some(status))`) or the
    /// user cancels (`Ok(None)`). No lease exists yet, so nothing is fenced
    /// and the wait has no ceiling.
    #[allow(clippy::too_many_arguments)]
    async fn soft_phase(
        &self,
        target: &RestartTarget,
        previous: &DaemonIdentity,
        clock: &dyn Clock,
        flight: &RestartFlight<'_>,
        progress: &mut Progress<'_>,
        drain_started: Instant,
        prepared: &mut bool,
    ) -> Result<Option<Value>, GuiError> {
        let mut renew_at = drain_started;
        let mut last_progress = None;
        loop {
            if flight.cancelled() {
                return Ok(None);
            }
            let now = clock.monotonic();
            if now >= renew_at {
                target
                    .rpc(RPC_TIMEOUT, |socket, budget| {
                        strata_client::drain_prepare(socket, true, budget)
                    })
                    .await?;
                *prepared = true;
                renew_at = now + RENEW_INTERVAL;
            }
            let status = target.status(RPC_TIMEOUT).await?;
            if identity(&status)? != *previous {
                return Err(failure(
                    Code::Busy,
                    "daemon_identity_changed",
                    "The daemon changed while preparing to restart",
                ));
            }
            let view = strata_client::drain_idle(&status)?;
            if view.idle && !flight.cancelled() {
                return Ok(Some(status));
            }
            let waited = clock.monotonic() - drain_started;
            let next = drain_wait::draining(&view, waited, false);
            if last_progress.as_ref() != Some(&next) {
                progress(next.clone());
                last_progress = Some(next);
            }
            // No ceiling here: nothing is fenced, background passes have
            // been asked to pause, and what is left (a user's push, say) is
            // shown with its age until it finishes or the user cancels.
            if !flight.cancelled() {
                clock.sleep(POLL_INTERVAL).await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drain_and_seal_inner(
        &self,
        target: &RestartTarget,
        acknowledgement: Option<u32>,
        clock: &dyn Clock,
        flight: &RestartFlight<'_>,
        progress: &mut Progress<'_>,
        lease: &mut DrainLease,
        prepared: &mut bool,
    ) -> Result<Option<RestartObservation>, GuiError> {
        let status = target.status(RPC_TIMEOUT).await?;
        strata_client::require_feature(&status, DRAIN_FEATURE)?;
        let previous = identity(&status)?;
        target.verify_job(previous.pid, true).await?;
        let first = self
            .check_bundle(target, &status, &previous.version, acknowledgement)
            .await?;
        if first.reregister {
            target.check_reregister().await?;
        }
        // Before any lease: a request waiting on a person refuses; a daemon
        // without the soft phase also refuses on long work, so writes are
        // never fenced for a wait that cannot end soon.
        if let Precheck::Busy(blockers) = drain_wait::precheck(&status, clock.now())? {
            return Err(drain_wait::busy_error("restart", blockers));
        }

        // The ceiling (DRAIN_WAIT) counts from the first lease, when writes
        // are fenced; a re-acquire after `lease_lost` keeps it. The soft
        // phase before it fences nothing and has no ceiling.
        let mut drain_started: Option<Instant> = None;
        let mut status = status;
        if strata_client::has_feature(&status, strata_client::DRAIN_PREPARE_FEATURE) {
            let started = clock.monotonic();
            match self
                .soft_phase(
                    target, &previous, clock, flight, progress, started, prepared,
                )
                .await?
            {
                Some(quiet) => status = quiet,
                None => return Ok(None),
            }
        }
        let mut first_status = Some(status);
        let mut renew_at = clock.monotonic();
        let mut last_progress = None;
        let mut not_idle_seen = 0u32;
        let mut seal_blockers: Vec<Value> = Vec::new();
        loop {
            if flight.cancelled() {
                return Ok(None);
            }
            let status = match first_status.take() {
                Some(status) => status,
                None => target.status(RPC_TIMEOUT).await?,
            };
            if identity(&status)? != previous {
                *lease = DrainLease::Absent;
                return Err(failure(
                    Code::Busy,
                    "daemon_identity_changed",
                    "The daemon changed while preparing to restart",
                ));
            }
            let Some(draining) = status.get("draining") else {
                return Err(failure(
                    Code::InvalidInput,
                    "invalid_drain_status",
                    "The daemon did not report its drain lease status",
                ));
            };
            if draining.is_null() {
                *lease = DrainLease::Absent;
            } else {
                let (Some(id), Some(sealed)) =
                    (draining["lease_id"].as_str(), draining["sealed"].as_bool())
                else {
                    return Err(failure(
                        Code::InvalidInput,
                        "invalid_drain_status",
                        "The daemon reported an invalid drain lease status",
                    ));
                };
                if lease.id() != Some(id) || sealed {
                    *lease = DrainLease::Absent;
                    return Err(failure(
                        Code::Busy,
                        "draining",
                        "Another operation is draining the daemon",
                    ));
                }
            }

            if flight.cancelled() {
                return Ok(None);
            }

            let now = clock.monotonic();
            if matches!(lease, DrainLease::Absent) || now >= renew_at {
                let existing = lease.id().map(str::to_owned);
                let expected = previous.clone();
                *lease = match target
                    .rpc(RPC_TIMEOUT, move |socket, budget| {
                        if let Some(id) = existing {
                            strata_client::drain_on(socket, Some(&id), budget)
                        } else {
                            strata_client::drain_acquire(socket, budget, |status| {
                                identity(status).is_ok_and(|peer| peer == expected)
                            })
                        }
                    })
                    .await
                {
                    Ok(id) if lease.id().is_none_or(|previous| previous == id) => {
                        DrainLease::Held(id)
                    }
                    Ok(_) => {
                        return Err(failure(
                            Code::Unknown,
                            "unexpected_lease",
                            "The daemon changed the drain lease during renewal",
                        ));
                    }
                    Err(error)
                        if matches!(lease, DrainLease::Held(_)) && busy(&error, "lease_lost") =>
                    {
                        DrainLease::Absent
                    }
                    Err(error) => {
                        if matches!(lease, DrainLease::Absent)
                            && error.code == Code::Unknown.as_str()
                        {
                            *lease = DrainLease::AcquisitionUncertain;
                        }
                        return Err(error);
                    }
                };
                if drain_started.is_none() && lease.id().is_some() {
                    drain_started = Some(now);
                }
                renew_at = now + RENEW_INTERVAL;
                continue;
            }

            let mut view = strata_client::drain_idle(&status)?;
            let idle = view.idle;
            // The seal said not_idle while the status showed nothing: show what
            // the seal named.
            if view.blockers.is_empty() && !seal_blockers.is_empty() {
                view.blockers = seal_blockers.clone();
            }
            let waited = drain_started.map_or(Duration::ZERO, |at| clock.monotonic() - at);
            let hidden = drain_wait::hidden_work(&view, not_idle_seen);
            let next = drain_wait::draining(&view, waited, hidden);
            if last_progress.as_ref() != Some(&next) {
                progress(next.clone());
                last_progress = Some(next.clone());
            }
            if idle && !flight.cancelled() {
                let id = lease
                    .id()
                    .expect("lease acquired before checking for idle")
                    .to_owned();
                // Verify the bundle again after waiting. Homebrew may have swapped it.
                let expected = self
                    .check_bundle(target, &status, &previous.version, acknowledgement)
                    .await?;
                target.verify_job(previous.pid, true).await?;
                // Codex r3 #5: never seal (stop) for a re-register that
                // could not bootstrap the app's daemon.
                if expected.reregister {
                    target.check_reregister().await?;
                }
                if !flight.begin_seal() {
                    return Ok(None);
                }
                // Mark the expected outage before the daemon can accept the seal.
                let wait = StartWait::new(clock.monotonic(), RESTART_TIMEOUT, STARTING_CAP);
                progress(UpdateState::Stopping);
                let then = if expected.reregister {
                    "stop"
                } else {
                    "restart"
                };
                match target
                    .rpc(RPC_TIMEOUT, move |socket, budget| {
                        strata_client::drain_seal(socket, &id, then, budget)
                    })
                    .await
                {
                    Err(error) if busy(&error, "not_idle") || busy(&error, "lease_lost") => {
                        if error.reason() == Some("lease_lost") {
                            *lease = DrainLease::Absent;
                        }
                        flight.retry_drain();
                        if busy(&error, "not_idle") {
                            not_idle_seen += 1;
                            seal_blockers = drain_wait::detail_blockers(&error);
                        }
                        progress(next);
                    }
                    Err(error) if error.code != Code::Unknown.as_str() => {
                        if error.code == Code::InvalidInput.as_str()
                            && error.reason() == Some("sealed")
                        {
                            *lease = DrainLease::Absent;
                        }
                        return Err(error);
                    }
                    // A completed send may have sealed the daemon. Observe it without
                    // replaying the write or attempting to release the lease.
                    result => {
                        return Ok(Some(RestartObservation {
                            previous,
                            expected_version: expected.version,
                            reregister: expected.reregister,
                            cdhash: expected.cdhash,
                            seal_error: result.err(),
                            wait,
                        }));
                    }
                }
            }

            if let Some(at) = drain_started {
                let waited = clock.monotonic() - at;
                if waited >= DRAIN_WAIT && !flight.cancelled() {
                    return Err(drain_wait::timeout_error("restart", view.blockers, waited));
                }
            }
            if !flight.cancelled() {
                clock.sleep(POLL_INTERVAL).await;
            }
        }
    }

    async fn check_bundle(
        &self,
        target: &RestartTarget,
        status: &Value,
        running_version: &str,
        acknowledgement: Option<u32>,
    ) -> Result<BundleDecision, GuiError> {
        let inspect = Arc::clone(&self.inspect_bundle);
        let login_home = target.login_home.clone();
        let bundle = blocking(move || inspect(&login_home)).await?;
        let version = bundle
            .daemon_version_output
            .trim()
            .strip_prefix("git-stratad ")
            .unwrap_or_default();
        let (Some(bundled), Some(running)) =
            (release_version(version), release_version(running_version))
        else {
            return Err(failure(
                Code::InvalidInput,
                "daemon_version_unreadable",
                "Could not verify the installed and running daemon versions",
            ));
        };
        if bundled < running {
            return Err(failure(
                Code::Unsupported,
                "older_bundled_daemon",
                format!(
                    "This app is older than the running daemon ({running_version}). Update the app first."
                ),
            ));
        }
        let live = status["store_schema"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok());
        if live.is_some_and(|schema| schema > bundle.store_schema) {
            return Err(failure(
                Code::Unsupported,
                "restart_schema_older",
                "The bundled daemon cannot open the current store schema",
            ));
        }
        if live.is_none_or(|schema| bundle.store_schema > schema)
            && acknowledgement != Some(bundle.store_schema)
        {
            return Err(GuiError::new(
                Code::NotConfirmed,
                "Confirm the store migration warning before restarting the daemon",
                json!({"reason": "schema_acknowledgement_required", "from_schema": live, "to_schema": bundle.store_schema}),
            ));
        }
        let running_hash = status["cdhash"]
            .as_str()
            .map(|value| value.to_ascii_lowercase());
        // Only the running image's hash proves what serves (Codex r3 #6): a
        // 0.3.4-0.3.6 daemon's `daemon.cdhash` hashes its file, which an
        // update may already have replaced, so such a daemon is re-registered.
        let reports_hash = super::registration::reports_running_hash(status);
        let reregister = version != running_version
            || !reports_hash
            || match (bundle.cdhash.as_deref(), running_hash.as_deref()) {
                (Some(bundled), Some(running)) => bundled != running,
                _ => true,
            };
        Ok(BundleDecision {
            version: version.to_owned(),
            reregister,
            cdhash: bundle.cdhash,
        })
    }
}

// The updater offers stable releases. Compare the three release components
// numerically and refuse unrecognized versions before taking the drain.
fn release_version(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut number = || {
        let part = parts.next()?;
        if !part.bytes().all(|c| c.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        part.parse().ok()
    };
    let version = [number()?, number()?, number()?];
    parts.next().is_none().then_some(version)
}

struct RestartTarget {
    socket: PathBuf,
    login_home: PathBuf,
    program: PathBuf,
    service: Arc<dyn ServiceManager>,
}

impl RestartTarget {
    async fn rpc<T: Send + 'static>(
        &self,
        budget: Duration,
        call: impl FnOnce(&Path, Duration) -> Result<T, StrataError> + Send + 'static,
    ) -> Result<T, GuiError> {
        let socket = self.socket.clone();
        blocking(move || call(&socket, budget).map_err(GuiError::from)).await
    }

    async fn status(&self, budget: Duration) -> Result<Value, GuiError> {
        self.rpc(budget, |socket, budget| {
            Ok(strata_client::call_within(
                socket,
                "daemon_status",
                json!({"verify": false}),
                strata_client::Kind::Read,
                budget,
            )?)
        })
        .await
    }

    /// Best effort: ends the soft phase. A failure leaves only its TTL.
    async fn end_prepare(&self) {
        let _ = self
            .rpc(RPC_TIMEOUT, |socket, budget| {
                strata_client::drain_prepare(socket, false, budget)
            })
            .await;
    }

    async fn release(&self, lease: String) -> Result<(), GuiError> {
        match self
            .rpc(RPC_TIMEOUT, move |socket, budget| {
                strata_client::drain_cancel(socket, &lease, budget)
            })
            .await
        {
            Err(error) if busy(&error, "lease_lost") => Ok(()),
            result => result,
        }
    }

    async fn verify_job(&self, pid: u32, require_respawn: bool) -> Result<(), GuiError> {
        let dump = self.owned_dump(require_respawn).await?;
        if job_field(&dump, "pid").and_then(|value| value.parse().ok()) != Some(pid) {
            return Err(failure(
                Code::Busy,
                "daemon_pid_mismatch",
                "The daemon answering the socket does not match the launch agent's PID",
            ));
        }
        if require_respawn && !has_restart_policy(&dump) {
            return Err(failure(
                Code::Unsupported,
                "agent_keepalive_mismatch",
                "The loaded launch agent must have KeepAlive.SuccessfulExit set to false",
            ));
        }
        Ok(())
    }

    /// Codex l2r2 #7: launchd's job for this app's plist and program,
    /// running or loaded between processes (no PID yet, e.g. right after
    /// access was allowed). An unloaded job is `agent_unloaded`.
    async fn owned_job(&self) -> Result<OwnedJob, GuiError> {
        let dump = self.owned_dump(false).await?;
        Ok(
            match job_field(&dump, "pid").and_then(|value| value.parse().ok()) {
                Some(pid) => OwnedJob::Running(pid),
                None => OwnedJob::AwaitingPid,
            },
        )
    }

    /// The loaded job's dump, verified to be this app's plist and program.
    async fn owned_dump(&self, require_respawn: bool) -> Result<String, GuiError> {
        let program = self.program.clone();
        let plist = plist_for_home(&self.login_home);
        let service = Arc::clone(&self.service);
        blocking(move || {
            if require_respawn && service.print_disabled(AGENT_LABEL)? {
                return Err(failure(
                    Code::Unsupported,
                    "agent_disabled",
                    "The daemon's launch agent is disabled",
                ));
            }
            let dump = service.print(AGENT_LABEL)?.ok_or_else(|| {
                failure(
                    Code::Busy,
                    "agent_unloaded",
                    "The daemon's launch agent is unloaded",
                )
            })?;
            let loaded_plist = scope::loaded_path(&dump).ok_or_else(|| {
                failure(
                    Code::InvalidInput,
                    "agent_path_unknown",
                    "Could not verify the daemon's launch agent path",
                )
            })?;
            if scope::anchored(Path::new(&loaded_plist)) != scope::anchored(&plist) {
                return Err(GuiError::foreign_agent(&loaded_plist, &plist));
            }
            let expected_program = program.canonicalize().ok();
            let loaded_program =
                job_field(&dump, "program").and_then(|path| Path::new(path).canonicalize().ok());
            if expected_program.is_none() || loaded_program != expected_program {
                return Err(failure(
                    Code::Unsupported,
                    "agent_program_mismatch",
                    "The launch agent does not run this app's bundled daemon",
                ));
            }
            Ok(dump)
        })
        .await
    }

    async fn wait_until_stopped(
        &self,
        clock: &dyn Clock,
        deadline: Instant,
    ) -> Result<(), GuiError> {
        loop {
            let service = Arc::clone(&self.service);
            let dump = blocking(move || service.print(AGENT_LABEL)).await?;
            let running = dump.as_deref().and_then(launchctl::printed_pid).flatten();
            if running.is_none() {
                return Ok(());
            }
            if clock.monotonic() >= deadline {
                return Err(failure(
                    Code::Busy,
                    "daemon_stop_timeout",
                    "The sealed daemon did not exit before re-registration",
                ));
            }
            let left = deadline.saturating_duration_since(clock.monotonic());
            clock.sleep(left.min(POLL_INTERVAL)).await;
        }
    }

    /// The socket's directory: the launch gate, stop intent and shutdown
    /// record live there.
    fn config_dir(&self) -> PathBuf {
        self.socket
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// Before a re-register changes anything: the plist must name the
    /// bundled daemon, and no earlier label change may still land.
    async fn check_reregister(&self) -> Result<(), GuiError> {
        let plist = plist_for_home(&self.login_home);
        let program = self.program.clone();
        let service = Arc::clone(&self.service);
        blocking(move || {
            crate::update::registration::check_plist_program(&plist, &program)?;
            if service.mutation_outstanding(AGENT_LABEL)? {
                return Err(crate::update::registration::launch_unsettled());
            }
            Ok(())
        })
        .await
    }

    async fn reregister(&self, clock: &dyn Clock, deadline: Instant) -> Result<(), GuiError> {
        self.wait_until_stopped(clock, deadline).await?;
        let plist = plist_for_home(&self.login_home);
        // Checked again after the stop: the plist may have changed while
        // the daemon drained. Nothing has changed yet; the job stays down.
        {
            let (plist, program) = (plist.clone(), self.program.clone());
            blocking(move || crate::update::registration::check_plist_program(&plist, &program))
                .await?;
        }
        let journal = Arc::new(crate::update::registration::journal(&self.login_home));
        // verify_job refused a disabled label before the drain (agent_disabled).
        let config_dir = self.config_dir();
        crate::update::reregister_journal::begin_known(&journal, true, &plist, &config_dir)?;
        let unwind = |journal: Arc<crate::update::txn::TxnStore>| {
            let service = Arc::clone(&self.service);
            blocking(move || {
                crate::update::reregister_journal::unwind(&journal, service.as_ref());
                Ok(())
            })
        };
        let service = Arc::clone(&self.service);
        crate::update::registration::drop_stamp_before(
            journal.path(),
            crate::update::registration::RegistrationChange::RestartReregister,
        );
        if let Err(error) =
            blocking(move || service::disable_and_bootout_stopped(service.as_ref())).await
        {
            let _ = unwind(Arc::clone(&journal)).await;
            return Err(error);
        }
        let printer = Arc::clone(&self.service);
        let outcome = service::wait_for_bootout(
            || {
                let service = Arc::clone(&printer);
                async move { blocking(move || service.print(AGENT_LABEL)).await }
            },
            &plist,
            clock,
            deadline
                .saturating_duration_since(clock.monotonic())
                .max(Duration::from_secs(5)),
            None,
        )
        .await;
        if outcome != service::BootoutOutcome::Unloaded {
            let _ = unwind(Arc::clone(&journal)).await;
            return Err(failure(
                Code::Busy,
                "bootout_still_loaded",
                "The launch agent did not unload after re-registration",
            ));
        }
        let _ = crate::update::reregister_journal::advance_unloaded(&journal, &config_dir);
        let service = Arc::clone(&self.service);
        let plist_for_bootstrap = plist.clone();
        let program = self.program.clone();
        let gate_dir = config_dir.clone();
        let update_json = journal.path().to_path_buf();
        let launch_journal = Arc::clone(&journal);
        // Codex r3 #1: a CLI stop that lands while the job is unloaded wins.
        // Codex r3 #5: a plist replaced after the unload is not bootstrapped
        // (the unwind re-enables the label; the job stays down).
        match blocking(move || {
            crate::update::registration::check_plist_program(&plist_for_bootstrap, &program)?;
            crate::update::registration::drop_stamp_before(
                &update_json,
                crate::update::registration::RegistrationChange::RestartBootstrap,
            );
            // Codex l2r1 #5: checked again inside the gated dispatch, after
            // `enable` and right before `bootstrap` (the plist can change
            // while this flow waits for the gate).
            // Codex l2r2 #4: the launch evidence is journaled right before
            // the bootstrap; a failure that may still land keeps it.
            let dispatched = std::cell::Cell::new(false);
            let result =
                crate::update::registration::gated_launch(&gate_dir, service.as_ref(), || {
                    service.enable(AGENT_LABEL)?;
                    crate::update::registration::recheck_stop(&gate_dir)?;
                    service::journaled_bootstrap(
                        service.as_ref(),
                        &plist_for_bootstrap,
                        Some(&program),
                        &gate_dir,
                        &launch_journal,
                        &dispatched,
                    )
                });
            if let Err(error) = &result {
                crate::update::reregister_journal::launch_failed(
                    &launch_journal,
                    service.as_ref(),
                    dispatched.get(),
                    error,
                );
            }
            result
        })
        .await
        {
            Ok(()) => {
                let service = Arc::clone(&self.service);
                let settled = Arc::clone(&journal);
                let _ = blocking(move || {
                    let _ = crate::update::reregister_journal::mark_bootstrapped(&settled);
                    crate::update::reregister_journal::settle(&settled, service.as_ref());
                    Ok(())
                })
                .await;
                Ok(())
            }
            Err(error) => {
                let _ = unwind(Arc::clone(&journal)).await;
                Err(error)
            }
        }
    }

    /// The shutdown record's identity now (`last_shutdown.json`).
    async fn shutdown_identity(&self) -> Option<String> {
        let dir = self.config_dir();
        blocking(move || Ok(crate::update::registration::last_shutdown_identity(&dir)))
            .await
            .ok()
            .flatten()
    }

    /// Codex l2r1 #3: the job read unloaded twice, and something other than
    /// this Restart unloaded it (Restart never unloads or SIGTERMs anything
    /// once its wait began): a 0.3.4–0.3.6 CLI's stop, which records no
    /// intent. Evidence, any of: this wait saw the new process (`seen_new`,
    /// a reply from a new PID, `starting` or its volume prompt); the app's own
    /// bootstrap landed and no daemon shut down since
    /// ([`reregister_journal::external_unload`]); or a daemon run ended on
    /// SIGTERM after the wait began (`baseline` is the record then). A
    /// failed read counts as a stop: the job stays down until Start.
    async fn stopped_externally(&self, seen_new: bool, baseline: Option<String>) -> bool {
        if seen_new {
            return true;
        }
        let dir = self.config_dir();
        let journal = crate::update::registration::journal(&self.login_home);
        blocking(move || {
            use crate::update::registration::{last_shutdown_identity, last_shutdown_mode};
            Ok(
                crate::update::reregister_journal::external_unload(&journal, &dir)
                    || (last_shutdown_mode(&dir).as_deref() == Some("sigterm")
                        && last_shutdown_identity(&dir) != baseline),
            )
        })
        .await
        .unwrap_or(true)
    }

    async fn job_loaded(&self) -> Result<bool, GuiError> {
        let service = Arc::clone(&self.service);
        blocking(move || Ok(service.print(AGENT_LABEL)?.is_some())).await
    }

    async fn bootstrap_job(&self) -> Result<(), GuiError> {
        let service = Arc::clone(&self.service);
        let plist = plist_for_home(&self.login_home);
        let config_dir = self.config_dir();
        let program = self.program.clone();
        let update_json = crate::update::cache::path(&self.login_home);
        // Codex r3 #1: the heal after two unloaded reads honors a CLI stop.
        // Codex r3 #5: and bootstraps only a plist naming the app's daemon.
        blocking(move || {
            crate::update::registration::check_plist_program(&plist, &program)?;
            crate::update::registration::drop_stamp_before(
                &update_json,
                crate::update::registration::RegistrationChange::RestartHeal,
            );
            crate::update::registration::gated_launch(&config_dir, service.as_ref(), || {
                service::bootstrap_checked(service.as_ref(), &plist, Some(&program))
            })
        })
        .await
    }
}

fn job_field<'a>(dump: &'a str, field: &str) -> Option<&'a str> {
    job_lines(dump).find_map(|(depth, line)| {
        let (key, value) = line.split_once(" = ")?;
        (depth == 1 && key == field && !value.ends_with('{')).then(|| value.trim())
    })
}

fn job_lines(dump: &str) -> impl Iterator<Item = (i32, &str)> {
    dump.lines().map(str::trim).scan(0, |depth, line| {
        if line.starts_with('}') {
            *depth -= 1;
        }
        let entry = (*depth, line);
        if line.ends_with('{') {
            *depth += 1;
        }
        Some(entry)
    })
}

pub(super) fn has_restart_policy(dump: &str) -> bool {
    // launchctl print reports the loaded SuccessfulExit=false condition
    // under semaphores. The plist on disk could have changed since bootstrap.
    let mut lines = job_lines(dump);
    lines.any(|(depth, line)| depth == 1 && line == "semaphores = {")
        && lines
            .take_while(|(depth, _)| *depth >= 2)
            .any(|(depth, line)| {
                depth == 2
                    && line.split_once("=>").is_some_and(|(condition, value)| {
                        condition.trim() == "successful exit" && value.trim() == "0"
                    })
            })
}

async fn reregister_and_wait(
    target: &RestartTarget,
    observation: &RestartObservation,
    clock: &dyn Clock,
    progress: &mut Progress<'_>,
) -> Result<Respawned, GuiError> {
    progress(UpdateState::StartingDaemon);
    target
        .reregister(clock, observation.wait.deadline())
        .await?;
    wait_for_respawn(target, observation, clock, progress).await
}

/// The macOS volume-permission prompt holds the daemon's store open.
fn permission_shaped(error: &GuiError) -> bool {
    busy(error, "store_unavailable")
        && matches!(
            error.detail["last_error"]["detail"]["errno"].as_i64(),
            Some(1 | 4 | 13)
        )
}

/// What the daemon's reply says it is waiting on, if it does.
fn waits_on(reply: &GuiError) -> Option<UpdateState> {
    if permission_shaped(reply) {
        Some(UpdateState::WaitingPermission)
    } else {
        UpdateState::waiting_startup(reply)
    }
}

/// The next Restart's check of a pending restart: one status read and
/// launchd's job, never a launchctl change. Only positive evidence
/// forgets it (Codex l2r1 #9): another build answering, or launchd no
/// longer running the restarted job. A `Busy starting` reply right after
/// access was allowed, a transient error, an unreadable job or this app's
/// job loaded between processes (Codex l2r2 #7) keeps it.
async fn pending_state(target: &RestartTarget, pending: &PendingRestart) -> Pending {
    let unknown = || Pending::Waiting(pending.state.clone());
    match target.status(RPC_TIMEOUT).await {
        Ok(status) => {
            let Ok(id) = identity(&status) else {
                return unknown();
            };
            let other_image = super::registration::reports_running_hash(&status)
                && matches!(
                    (pending.cdhash.as_deref(), status["cdhash"].as_str()),
                    (Some(expected), Some(found)) if !expected.eq_ignore_ascii_case(found)
                );
            if id.version != pending.expected_version || other_image {
                return Pending::Gone;
            }
            // launchd's process for this plist and program serves the
            // expected build: the restart's target, whether or not launchd
            // respawned it after access was allowed.
            match target.verify_job(id.pid, false).await {
                Ok(()) => {
                    super::registration::record_serving(
                        &target.login_home,
                        &super::registration::RegistrationStamp::from_bundle(
                            &pending.expected_version,
                            pending.cdhash.clone(),
                        ),
                        &target.program,
                        target.service.as_ref(),
                    );
                    Pending::Finished
                }
                Err(error) if job_changed(&error) => Pending::Gone,
                Err(_) => unknown(),
            }
        }
        // The prompt, `Busy starting` or a transient failure: launchd's job
        // decides. Running or awaiting its PID, this app's job is still the
        // restart's target; only an unloaded or changed job is gone.
        Err(reply) => match target.owned_job().await {
            Ok(OwnedJob::Running(_) | OwnedJob::AwaitingPid) => waits_on(&reply)
                .and_then(|state| state.pending())
                .map_or_else(unknown, Pending::Waiting),
            Err(error) if job_changed(&error) => Pending::Gone,
            Err(_) => unknown(),
        },
    }
}

/// A launchd read proving the restarted job is no longer this app's job.
fn job_changed(error: &GuiError) -> bool {
    matches!(
        error.reason(),
        Some("agent_unloaded" | "agent_program_mismatch" | "foreign_agent")
    )
}

async fn wait_for_respawn(
    target: &RestartTarget,
    observation: &RestartObservation,
    clock: &dyn Clock,
    progress: &mut Progress<'_>,
) -> Result<Respawned, GuiError> {
    // Bounded (Codex r3 #4): the permission wait no longer suspends the
    // deadline. A wait that ends on the prompt is PermissionPending. Only a
    // `starting` answer moves the deadline, up to the cap.
    let mut wait = observation.wait;
    let waiting = UpdateState::WaitingDaemon { since: clock.now() };
    let mut shown = waiting.clone();
    // Codex l2r2 #7: the prompt was the last conclusive read. A transient
    // error afterwards keeps it (only a reply proves the prompt passed), so
    // a wait that ends on one is still pending.
    let mut prompt = false;
    let mut pending = None;
    let mut last_mismatch = None;
    let mut mismatched_cdhash: Option<String> = None;
    let mut unloaded = 0_u8;
    let mut healed = false;
    // Codex l2r1 #3: what this wait starts from, for telling a stop by a
    // CLI that records no intent from an unload nobody asked for.
    let baseline = target.shutdown_identity().await;
    let mut seen_new = false;
    progress(waiting.clone());
    // The stop and a re-registration used up the budget.
    wait.read(clock.monotonic(), false);
    let mut deadline = wait.deadline();
    loop {
        let left = deadline.saturating_duration_since(clock.monotonic());
        if left.is_zero() {
            break;
        }
        let budget = left.min(RPC_TIMEOUT);
        let status = tokio::time::timeout(budget, target.status(budget))
            .await
            .unwrap_or_else(|_| Err(GuiError::timeout("daemon_status", budget.as_secs())));
        let on = status.as_ref().err().and_then(waits_on);
        let asking = on == Some(UpdateState::WaitingPermission);
        wait.read(clock.monotonic(), on.is_some() && !asking);
        deadline = wait.deadline();
        if let Some(state) = &on {
            seen_new = true;
            prompt |= asking;
            pending = state.pending();
        } else if status.is_ok() {
            prompt = false;
            pending = None;
        }
        let show = on.unwrap_or_else(|| waiting.clone());
        if show != shown {
            shown = show.clone();
            progress(show);
        }
        if clock.monotonic() >= deadline {
            break;
        }
        if asking {
            let left = deadline.saturating_duration_since(clock.monotonic());
            clock.sleep(left.min(POLL_INTERVAL)).await;
            continue;
        }
        if status.is_err() {
            match target.job_loaded().await {
                Ok(false) => {
                    unloaded = unloaded.saturating_add(1);
                    if unloaded >= 2 {
                        if healed {
                            return Err(failure(
                                Code::Busy,
                                "agent_removed",
                                "The daemon's launch agent was removed after the restart",
                            ));
                        }
                        if target.stopped_externally(seen_new, baseline.clone()).await {
                            return Err(crate::update::registration::cli_stopped());
                        }
                        target.bootstrap_job().await?;
                        healed = true;
                        unloaded = 0;
                    }
                }
                Ok(true) => unloaded = 0,
                Err(_) => {}
            }
        }
        if clock.monotonic() >= deadline {
            break;
        }
        if let Ok(status) = &status
            && let Ok(candidate) = identity(status)
            && candidate.pid != observation.previous.pid
            && candidate.started > observation.previous.started
        {
            seen_new = true;
            let found_cdhash = status["cdhash"].as_str();
            if candidate.version != observation.expected_version {
                last_mismatch = Some("daemon_version_mismatch");
            } else if let (Some(expected), Some(found)) =
                (observation.cdhash.as_deref(), found_cdhash)
                && super::registration::reports_running_hash(status)
                && !expected.eq_ignore_ascii_case(found)
            {
                // Same version, another running image: not the restarted
                // bundle (Codex r3 #6). Keep waiting; report both hashes.
                last_mismatch = Some("daemon_cdhash_mismatch");
                mismatched_cdhash = Some(found.to_ascii_lowercase());
            } else {
                let left = deadline.saturating_duration_since(clock.monotonic());
                match tokio::time::timeout(left, target.verify_job(candidate.pid, false)).await {
                    Ok(Ok(())) if clock.monotonic() < deadline => return Ok(Respawned::Serving),
                    Ok(Err(error)) if error.reason() == Some("daemon_pid_mismatch") => {
                        last_mismatch = Some("daemon_pid_mismatch")
                    }
                    _ => {}
                }
            }
        }
        let left = deadline.saturating_duration_since(clock.monotonic());
        clock.sleep(left.min(POLL_INTERVAL)).await;
    }
    if let Some(pending) = pending.filter(|_| prompt || wait.capped()) {
        // The last conclusive read was the permission prompt or `starting`: a
        // new process launchd runs from this app's plist and program waits on
        // it, or (access just allowed) the job is loaded between processes.
        match target.owned_job().await {
            Ok(OwnedJob::Running(pid)) if pid != observation.previous.pid => {
                return Ok(Respawned::Pending(pending));
            }
            Ok(OwnedJob::AwaitingPid) => return Ok(Respawned::Pending(pending)),
            // Another registration: never pending on it.
            Err(error)
                if matches!(
                    error.reason(),
                    Some("agent_path_unknown" | "agent_program_mismatch" | "foreign_agent")
                ) =>
            {
                return Err(error);
            }
            _ => {}
        }
    }
    let mut detail = json!({"reason": last_mismatch.unwrap_or("restart_timeout"), "expected_version": observation.expected_version});
    if last_mismatch == Some("daemon_cdhash_mismatch") {
        detail["expected_cdhash"] = json!(observation.cdhash);
        detail["found_cdhash"] = json!(mismatched_cdhash);
    }
    Err(GuiError::new(
        Code::Busy,
        "Could not verify a new daemon with the expected version within 150 seconds",
        detail,
    ))
}

fn identity(status: &Value) -> Result<DaemonIdentity, GuiError> {
    DaemonIdentity::deserialize(status)
        .ok()
        .filter(|identity| identity.pid > 0)
        .ok_or_else(|| {
            failure(
                Code::InvalidInput,
                "daemon_identity_unknown",
                "The daemon did not report its PID, start time and version",
            )
        })
}

fn busy(error: &GuiError, reason: &str) -> bool {
    error.code == Code::Busy.as_str() && error.reason() == Some(reason)
}

fn failure(code: Code, reason: &str, message: impl Into<String>) -> GuiError {
    GuiError::new(code, message, json!({"reason": reason}))
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, GuiError> + Send + 'static,
) -> Result<T, GuiError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| GuiError::internal(format!("daemon restart worker failed: {error}")))?
}

pub(super) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
    fn monotonic(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, duration: Duration) -> UpdateFuture<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

pub async fn command(
    window: &WebviewWindow,
    acknowledgement: Option<u32>,
    progress: Channel<Value>,
) -> Result<(), GuiError> {
    let controller = window.try_state::<RestartController>().ok_or_else(|| {
        failure(
            Code::Unsupported,
            "bundle_inspector_unavailable",
            "The installed bundle inspector is unavailable",
        )
    })?;
    let socket = window
        .state::<AppState>()
        .socket()
        .ok_or_else(GuiError::no_home)?;
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(GuiError::no_home)?;
    let login_home = scope::lifecycle_scope(Path::new(&home), scope::login_home().as_deref())?;
    let program = PathBuf::from(Operation::DaemonVersion.argv().0);
    let app_executable = program
        .with_file_name("git-strata-desktop")
        .canonicalize()
        .ok();
    let running = std::env::current_exe()
        .ok()
        .and_then(|path| path.canonicalize().ok());
    if app_executable.is_none() || running != app_executable {
        return Err(failure(
            Code::Unsupported,
            "installed_bundle_required",
            "Open the installed GIT STRATA app to restart its daemon",
        ));
    }
    let target = RestartTarget {
        socket: PathBuf::from(socket),
        login_home,
        program,
        service: Arc::new(Launchctl::new()),
    };
    controller
        .run(&target, acknowledgement, &SystemClock, &mut |state| {
            let view = window.state::<super::state::Presentation>();
            let _ = progress.send(view.wire_progress(state));
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread;

    use super::*;

    const OLD_PID: u32 = 41;
    const NEW_PID: u32 = 42;
    /// A `pids` entry for a job launchd shows loaded from this app's plist
    /// and program between processes (no `pid` line yet).
    const AWAITING_PID: u32 = u32::MAX;
    const OLD_VERSION: &str = "0.3.10";
    const BUNDLE_VERSION: &str = "0.3.11";
    const RESTART_POLICY: &str = "\tsemaphores = {\n\t\tsuccessful exit => 0\n\t}\n";

    struct FakeClock {
        start: Instant,
        elapsed: AtomicU64,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                elapsed: AtomicU64::new(0),
            }
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH + (self.monotonic() - self.start)
        }
        fn monotonic(&self) -> Instant {
            self.start + Duration::from_secs(self.elapsed.load(Ordering::Relaxed))
        }
        fn sleep(&self, duration: Duration) -> UpdateFuture<'_, ()> {
            Box::pin(async move {
                self.elapsed
                    .fetch_add(duration.as_secs(), Ordering::Relaxed);
            })
        }
    }

    struct FakeService {
        pids: Mutex<VecDeque<u32>>,
        disabled: Mutex<VecDeque<bool>>,
        policy: Mutex<&'static str>,
        plist: PathBuf,
        program: PathBuf,
        trace: Mutex<Vec<&'static str>>,
        /// An earlier label change that can still land.
        outstanding: AtomicBool,
        /// After this verb, the plist on disk names this other program.
        swap_plist: Mutex<Option<(&'static str, PathBuf)>>,
        /// On the next outstanding-label-change probe (inside the launch
        /// gate, before dispatch), the plist names this other program.
        swap_on_probe: Mutex<Option<PathBuf>>,
    }

    impl FakeService {
        fn after(&self, verb: &'static str) {
            self.trace.lock().unwrap().push(verb);
            let mut swap = self.swap_plist.lock().unwrap();
            if swap.as_ref().is_some_and(|(at, _)| *at == verb) {
                let (_, other) = swap.take().unwrap();
                crate::update::registration::write_test_plist(&self.plist, &other);
            }
        }
    }

    impl ServiceManager for FakeService {
        fn mutation_outstanding(&self, label: &str) -> Result<bool, GuiError> {
            assert_eq!(label, AGENT_LABEL);
            if let Some(other) = self.swap_on_probe.lock().unwrap().take() {
                crate::update::registration::write_test_plist(&self.plist, &other);
            }
            Ok(self.outstanding.load(Ordering::Relaxed))
        }

        fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
            assert_eq!(label, AGENT_LABEL);
            let pid = self
                .pids
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected launch agent probe");
            if pid == 0 {
                return Ok(None);
            }
            let exit = if pid == OLD_PID { 0 } else { 75 };
            let policy = *self.policy.lock().unwrap();
            let pid = if pid == AWAITING_PID {
                String::new()
            } else {
                format!("\tpid = {pid}\n")
            };
            Ok(Some(format!(
                "gui/501/{AGENT_LABEL} = {{\n\tpath = {}\n\tprogram = {}\n{pid}\tlast exit code = {exit}\n{policy}\tproperties = runatload\n}}",
                self.plist.display(),
                self.program.display(),
            )))
        }

        fn print_disabled(&self, label: &str) -> Result<bool, GuiError> {
            assert_eq!(label, AGENT_LABEL);
            Ok(self
                .disabled
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected disabled-state probe"))
        }

        fn kickstart(&self, _: &str) -> Result<(), GuiError> {
            panic!("restart must not kickstart a possibly changed binary")
        }
        fn disable(&self, label: &str) -> Result<(), GuiError> {
            assert_eq!(label, AGENT_LABEL);
            self.trace.lock().unwrap().push("disable");
            Ok(())
        }
        fn bootout(&self, _: &str) -> Result<(), GuiError> {
            panic!("re-register must not call an unbound bootout")
        }
        fn bootout_targeted(
            &self,
            label: &str,
            target: crate::service::launchctl::BootoutTarget,
        ) -> Result<(), GuiError> {
            assert_eq!(label, AGENT_LABEL);
            assert!(matches!(
                target,
                crate::service::launchctl::BootoutTarget::Stopped
            ));
            self.after("bootout");
            Ok(())
        }
        fn enable(&self, label: &str) -> Result<(), GuiError> {
            assert_eq!(label, AGENT_LABEL);
            self.after("enable");
            Ok(())
        }
        fn bootstrap(&self, plist: &Path) -> Result<(), GuiError> {
            assert_eq!(plist, &self.plist);
            self.after("bootstrap");
            Ok(())
        }
    }

    enum FakeReply {
        Envelope(Value),
        Raw(&'static str),
        Disconnect,
    }

    struct Exchange {
        method: &'static str,
        params: Value,
        reply: FakeReply,
        follow_up: Option<Box<Exchange>>,
    }

    impl Exchange {
        fn status(data: Value) -> Self {
            Self {
                method: "daemon_status",
                params: json!({"verify":false}),
                reply: FakeReply::Envelope(ok(data)),
                follow_up: None,
            }
        }

        fn disconnected_status() -> Self {
            Self {
                method: "daemon_status",
                params: json!({"verify":false}),
                reply: FakeReply::Disconnect,
                follow_up: None,
            }
        }

        fn drain(params: Value, reply: Option<Value>) -> Self {
            Self {
                method: "drain",
                params,
                reply: reply.map_or(FakeReply::Disconnect, FakeReply::Envelope),
                follow_up: None,
            }
        }

        fn followed_by(mut self, exchange: Self) -> Self {
            self.follow_up = Some(Box::new(exchange));
            self
        }
    }

    struct FakeSocket {
        dir: tempfile::TempDir,
        socket: PathBuf,
        finished: Arc<AtomicBool>,
        thread: thread::JoinHandle<()>,
    }

    impl FakeSocket {
        fn new(script: Vec<Exchange>) -> Self {
            Self::with_request_hook(script, |_| {})
        }

        fn with_request_hook(
            script: Vec<Exchange>,
            mut on_request: impl FnMut(&Value) + Send + 'static,
        ) -> Self {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let socket = dir.path().join("daemon.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let finished = Arc::new(AtomicBool::new(false));
            let done = finished.clone();
            let thread = thread::spawn(move || {
                let mut script = VecDeque::from(script);
                while !done.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(1)))
                                .unwrap();
                            let mut reader = BufReader::new(&stream);
                            let mut writer = &stream;
                            let mut exchange = script.pop_front().expect("unexpected connection");
                            loop {
                                let mut line = String::new();
                                reader.read_line(&mut line).unwrap();
                                assert!(
                                    !line.is_empty(),
                                    "expected {} on this connection",
                                    exchange.method
                                );
                                let request: Value = serde_json::from_str(&line).unwrap();
                                assert_eq!(request["method"], exchange.method);
                                assert_eq!(request["params"], exchange.params);
                                on_request(&request);
                                match exchange.reply {
                                    FakeReply::Envelope(mut reply) => {
                                        reply
                                            .as_object_mut()
                                            .unwrap()
                                            .entry("id")
                                            .or_insert_with(|| request["id"].clone());
                                        writeln!(writer, "{reply}").unwrap();
                                    }
                                    FakeReply::Raw(line) => writeln!(writer, "{line}").unwrap(),
                                    FakeReply::Disconnect => break,
                                }
                                let Some(follow_up) = exchange.follow_up else {
                                    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
                                    break;
                                };
                                exchange = *follow_up;
                            }
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(error) => panic!("fake daemon accept: {error}"),
                    }
                }
                assert!(
                    script.is_empty(),
                    "{} fake daemon requests did not arrive",
                    script.len()
                );
            });
            Self {
                dir,
                socket,
                finished,
                thread,
            }
        }

        fn target(&self, pids: &[u32], disabled: &[bool]) -> (RestartTarget, Arc<FakeService>) {
            let login_home = self.dir.path().to_path_buf();
            let program = login_home
                .join("GIT STRATA.app")
                .join("Contents/MacOS/git-stratad");
            std::fs::create_dir_all(program.parent().unwrap()).unwrap();
            std::fs::write(&program, b"fixture only").unwrap();
            // The app's plist names the bundled daemon (Codex r3 #5).
            crate::update::registration::write_test_plist(&plist_for_home(&login_home), &program);
            let service = Arc::new(FakeService {
                pids: Mutex::new(pids.iter().copied().collect()),
                disabled: Mutex::new(disabled.iter().copied().collect()),
                policy: Mutex::new(RESTART_POLICY),
                plist: plist_for_home(&login_home),
                program: program.clone(),
                trace: Mutex::new(Vec::new()),
                outstanding: AtomicBool::new(false),
                swap_plist: Mutex::new(None),
                swap_on_probe: Mutex::new(None),
            });
            let target = RestartTarget {
                socket: self.socket.clone(),
                login_home,
                program,
                service: service.clone(),
            };
            (target, service)
        }

        fn finish(self, service: &FakeService) {
            self.finished.store(true, Ordering::Relaxed);
            self.thread.join().unwrap();
            assert!(service.pids.lock().unwrap().is_empty());
            assert!(service.disabled.lock().unwrap().is_empty());
        }
    }

    fn ok(data: Value) -> Value {
        json!({"ok": true, "data": data, "error": null})
    }

    fn refused(reason: &str) -> Value {
        json!({"ok":false,"data":{},"error":{"code":"Busy","message":reason,"detail":{"reason":reason}}})
    }

    fn status(pid: u32, version: &str, lease: Option<&str>) -> Value {
        let started = if pid == OLD_PID {
            "2026-11-17T17:00:00Z"
        } else {
            "2026-11-17T17:00:01Z"
        };
        json!({
            "pid": pid, "version": version, "started": started, "store_schema": 7,
            "features": [DRAIN_FEATURE], "holds": [], "inflight": [],
            "draining": lease.map(|id| json!({"lease_id":id, "sealed":false, "then":null})),
        })
    }

    fn old(lease: Option<&str>) -> Exchange {
        Exchange::status(status(OLD_PID, OLD_VERSION, lease))
    }

    fn permission_status() -> Exchange {
        let mut permission = refused("store_unavailable");
        permission["error"]["detail"]["last_error"] = json!({"detail": {"errno": 13}});
        Exchange {
            reply: FakeReply::Envelope(permission),
            ..Exchange::disconnected_status()
        }
    }

    fn acquire(id: &str) -> Exchange {
        old(None).followed_by(Exchange::drain(
            json!({"on":true,"ttl_s":120}),
            Some(ok(json!({"lease_id":id}))),
        ))
    }

    fn seal(id: &str, reply: Option<Value>) -> Exchange {
        Exchange::drain(json!({"seal":true,"lease_id":id,"then":"stop"}), reply)
    }

    fn seal_restart(id: &str, reply: Option<Value>) -> Exchange {
        Exchange::drain(json!({"seal":true,"lease_id":id,"then":"restart"}), reply)
    }

    fn cancel(id: &str) -> Exchange {
        Exchange::drain(json!({"on":false,"lease_id":id}), Some(ok(json!({}))))
    }

    fn bundle(version: &'static str, schema: u32) -> RestartController {
        RestartController::new(move |_| {
            Ok(RestartBundle {
                daemon_version_output: format!("git-stratad {version}\n"),
                store_schema: schema,
                cdhash: None,
            })
        })
    }

    #[tokio::test]
    async fn brew_replaced_bundle_restarts_only_after_verified_drain() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("brew-restart"),
            old(Some("brew-restart")),
            seal("brew-restart", Some(ok(json!({})))),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, NEW_PID], &[false; 2]);
        let mut events = Vec::new();
        bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |state| {
                events.push(state)
            })
            .await
            .unwrap();
        socket.finish(&service);
        assert!(events.contains(&UpdateState::Stopping));
        assert!(events.contains(&UpdateState::StartingDaemon));
        assert_eq!(events.last(), Some(&UpdateState::Done));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
    }

    /// Another daemon binary next to the app's (Codex r3 #5 fixtures).
    fn other_program(target: &RestartTarget) -> PathBuf {
        let other = target.login_home.join("other-stratad");
        std::fs::write(&other, b"another daemon").unwrap();
        other
    }

    #[tokio::test]
    async fn restart_refuses_before_the_seal_when_the_plist_names_another_program() {
        // Already wrong before the drain: refused before any lease.
        let socket = FakeSocket::new(vec![old(None)]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        crate::update::registration::write_test_plist(
            &plist_for_home(&target.login_home),
            &other_program(&target),
        );
        let mut events = Vec::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |state| {
                events.push(state)
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert!(events.is_empty(), "{events:?}");
        assert!(service.trace.lock().unwrap().is_empty());

        // Changed during the drain: the lease is released and nothing sealed.
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            cancel("first"),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID], &[false, false]);
        let (plist, other) = (plist_for_home(&target.login_home), other_program(&target));
        let calls = Mutex::new(0);
        let controller = RestartController::new(move |_| {
            let mut n = calls.lock().unwrap();
            *n += 1;
            if *n == 2 {
                crate::update::registration::write_test_plist(&plist, &other);
            }
            Ok(RestartBundle {
                daemon_version_output: format!("git-stratad {BUNDLE_VERSION}\n"),
                store_schema: 7,
                cdhash: None,
            })
        });
        let mut events = Vec::new();
        let error = controller
            .run(&target, None, &FakeClock::new(), &mut |state| {
                events.push(state)
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert!(!events.contains(&UpdateState::Stopping), "{events:?}");
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restart_refuses_before_the_seal_while_a_label_change_is_outstanding() {
        let socket = FakeSocket::new(vec![old(None)]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        service.outstanding.store(true, Ordering::Relaxed);
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("launch_in_flight"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_plist_replaced_after_the_unload_is_not_bootstrapped() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("swap"),
            old(Some("swap")),
            seal("swap", Some(ok(json!({})))),
        ]);
        // The unwind re-checks the label after enabling it (third probe).
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 3]);
        *service.swap_plist.lock().unwrap() = Some(("bootout", other_program(&target)));
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        // Unwound: the label is enabled again; the job stays down.
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable"]
        );
    }

    /// Codex l2r1 #5: the plist is replaced after the pre-gate check (while
    /// the flow waits for the launch gate, or during `enable`): the program
    /// is checked again inside the gated dispatch, right before bootstrap.
    #[tokio::test]
    async fn a_plist_replaced_during_the_gated_enable_is_not_bootstrapped() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("gated"),
            old(Some("gated")),
            seal("gated", Some(ok(json!({})))),
        ]);
        // The unwind re-checks the label after enabling it (third probe).
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 3]);
        *service.swap_plist.lock().unwrap() = Some(("enable", other_program(&target)));
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "enable"]
        );
    }

    /// A respawn (same binary) whose job reads unloaded twice with no sign
    /// of anyone stopping it: the heal bootstraps only the app's plist. The
    /// plist is replaced when the seal arrives.
    #[tokio::test]
    async fn the_heal_does_not_bootstrap_a_plist_that_names_another_program() {
        let swap: Arc<Mutex<Option<(PathBuf, PathBuf)>>> = Arc::default();
        let on_seal = Arc::clone(&swap);
        let socket = FakeSocket::with_request_hook(
            vec![
                Exchange::status(same_binary_status(OLD_PID, None)),
                Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                    json!({"on":true,"ttl_s":120}),
                    Some(ok(json!({"lease_id":"heal"}))),
                )),
                Exchange::status(same_binary_status(OLD_PID, Some("heal"))),
                seal_restart("heal", Some(ok(json!({})))),
                Exchange::disconnected_status(),
                Exchange::disconnected_status(),
            ],
            move |request| {
                if request["params"]["seal"] == json!(true)
                    && let Some((plist, other)) = on_seal.lock().unwrap().take()
                {
                    crate::update::registration::write_test_plist(&plist, &other);
                }
            },
        );
        // Two drain probes, two unloaded reads.
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
        *swap.lock().unwrap() = Some((plist_for_home(&target.login_home), other_program(&target)));
        let error = same_binary_bundle()
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    /// Codex l2r1 #5 (residual from slice B): the heal's program check is
    /// repeated inside the gated dispatch. The plist is replaced after the
    /// heal's early check, while the launch gate waits for label changes to
    /// settle: nothing is bootstrapped.
    #[tokio::test]
    async fn the_heal_checks_the_program_again_inside_the_gate() {
        let socket = FakeSocket::new(vec![
            Exchange::status(same_binary_status(OLD_PID, None)),
            Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                json!({"on":true,"ttl_s":120}),
                Some(ok(json!({"lease_id":"gated-heal"}))),
            )),
            Exchange::status(same_binary_status(OLD_PID, Some("gated-heal"))),
            seal_restart("gated-heal", Some(ok(json!({})))),
            Exchange::disconnected_status(),
            Exchange::disconnected_status(),
        ]);
        // Two drain probes, two unloaded reads.
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
        *service.swap_on_probe.lock().unwrap() = Some(other_program(&target));
        let error = same_binary_bundle()
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_program_mismatch"));
        assert!(
            service.swap_on_probe.lock().unwrap().is_none(),
            "the plist was replaced inside the gate"
        );
        assert!(service.trace.lock().unwrap().is_empty(), "no bootstrap");
    }

    /// Codex l2r1 #3: a 0.3.4–0.3.6 CLI boots out the job Restart just
    /// bootstrapped, before its process ran (no new shutdown record). The
    /// app's `bootstrapped` evidence makes it a stop: no heal.
    #[tokio::test]
    async fn a_frozen_bootout_of_the_restarted_job_is_not_healed() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("frozen"),
            old(Some("frozen")),
            seal("frozen", Some(ok(json!({})))),
            Exchange::disconnected_status(),
            Exchange::disconnected_status(),
        ]);
        // Two drain probes, two during the re-register, two unloaded reads.
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, 0, 0], &[false; 2]);
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("cli_stopped"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
    }

    /// Codex l2r1 #3: the respawned process waits on the volume prompt and
    /// a frozen CLI boots it out (its early SIGTERM is recorded). Having seen
    /// the new process, two unloaded reads are a stop: no heal.
    #[tokio::test]
    async fn a_frozen_stop_during_the_permission_wait_is_not_healed() {
        let socket = FakeSocket::new(vec![
            Exchange::status(same_binary_status(OLD_PID, None)),
            Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                json!({"on":true,"ttl_s":120}),
                Some(ok(json!({"lease_id":"prompt"}))),
            )),
            Exchange::status(same_binary_status(OLD_PID, Some("prompt"))),
            seal_restart("prompt", Some(ok(json!({})))),
            permission_status(),
            Exchange::disconnected_status(),
            Exchange::disconnected_status(),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
        let error = same_binary_bundle()
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("cli_stopped"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    /// Codex l2r1 #3: a new daemon run ended on SIGTERM during the wait
    /// (recorded after the wait began) and the job is gone: a stop, even
    /// though no poll saw the new process.
    #[tokio::test]
    async fn a_sigterm_recorded_during_the_wait_is_not_healed() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        let socket = FakeSocket::with_request_hook(
            vec![
                Exchange::status(same_binary_status(OLD_PID, None)),
                Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                    json!({"on":true,"ttl_s":120}),
                    Some(ok(json!({"lease_id":"term"}))),
                )),
                Exchange::status(same_binary_status(OLD_PID, Some("term"))),
                seal_restart("term", Some(ok(json!({})))),
                Exchange::disconnected_status(),
                Exchange::disconnected_status(),
            ],
            move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            },
        );
        let config = socket.dir.path().to_path_buf();
        std::fs::write(
            config.join("last_shutdown.json"),
            r#"{"mode":"restart","epoch":"old"}"#,
        )
        .unwrap();
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
        let clock = FakeClock::new();
        let error = same_binary_bundle()
            .run(&target, None, &clock, &mut |state| {
                // The wait began: a new run is SIGTERMed and records it.
                if matches!(state, UpdateState::WaitingDaemon { .. }) {
                    std::fs::write(
                        config.join("last_shutdown.json"),
                        r#"{"mode":"sigterm","epoch":"new"}"#,
                    )
                    .unwrap();
                }
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert!(requests.load(Ordering::SeqCst) >= 6);
        assert_eq!(error.reason(), Some("cli_stopped"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    fn same_binary_bundle() -> RestartController {
        RestartController::new(move |_| {
            Ok(RestartBundle {
                daemon_version_output: format!("git-stratad {OLD_VERSION}\n"),
                store_schema: 7,
                cdhash: Some("aaaaaaaaaaaaaaaa".into()),
            })
        })
    }

    fn same_binary_status(pid: u32, lease: Option<&str>) -> Value {
        let mut body = status(pid, OLD_VERSION, lease);
        body["features"] = json!([
            DRAIN_FEATURE,
            "daemon.cdhash",
            crate::update::registration::CDHASH_RUNNING_FEATURE
        ]);
        body["cdhash"] = json!("AAAAAAAAAAAAAAAA");
        body
    }

    #[tokio::test]
    async fn a_same_binary_restart_still_respawns_without_bootstrap() {
        let socket = FakeSocket::new(vec![
            Exchange::status(same_binary_status(OLD_PID, None)),
            Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                json!({"on":true,"ttl_s":120}),
                Some(ok(json!({"lease_id":"same"}))),
            )),
            Exchange::status(same_binary_status(OLD_PID, Some("same"))),
            seal_restart("same", Some(ok(json!({})))),
            Exchange::status(same_binary_status(NEW_PID, None)),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, NEW_PID], &[false; 2]);
        same_binary_bundle()
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap();
        socket.finish(&service);
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn check_bundle_reregisters_a_daemon_without_the_running_hash_feature() {
        let socket = FakeSocket::new(Vec::new());
        let (target, _service) = socket.target(&[], &[]);
        let controller = same_binary_bundle();
        // A 0.3.4-0.3.6 daemon: same version and the bundle's hash, but the
        // hash is its file's, not its running image's.
        let mut file_hash = same_binary_status(OLD_PID, None);
        file_hash["features"] = json!([DRAIN_FEATURE, "daemon.cdhash"]);
        let decision = controller
            .check_bundle(&target, &file_hash, OLD_VERSION, None)
            .await
            .unwrap();
        assert!(decision.reregister);
        let running = same_binary_status(OLD_PID, None);
        let decision = controller
            .check_bundle(&target, &running, OLD_VERSION, None)
            .await
            .unwrap();
        assert!(!decision.reregister);
        let mut other = same_binary_status(OLD_PID, None);
        other["cdhash"] = json!("bbbbbbbbbbbbbbbb");
        let decision = controller
            .check_bundle(&target, &other, OLD_VERSION, None)
            .await
            .unwrap();
        assert!(decision.reregister);
    }

    #[tokio::test]
    async fn a_respawn_with_another_hash_is_not_the_restarted_daemon() {
        let mut other = same_binary_status(NEW_PID, None);
        other["cdhash"] = json!("BBBBBBBBBBBBBBBB");
        let mut script = vec![
            Exchange::status(same_binary_status(OLD_PID, None)),
            Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                json!({"on":true,"ttl_s":120}),
                Some(ok(json!({"lease_id":"same"}))),
            )),
            Exchange::status(same_binary_status(OLD_PID, Some("same"))),
            seal_restart("same", Some(ok(json!({})))),
        ];
        script.extend((0..30).map(|_| Exchange::status(other.clone())));
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID], &[false; 2]);
        let clock = FakeClock::new();
        let error = same_binary_bundle()
            .run(&target, None, &clock, &mut |state| {
                if matches!(state, UpdateState::WaitingDaemon { .. })
                    && clock.elapsed.load(Ordering::Relaxed) == 0
                {
                    clock.elapsed.store(120, Ordering::Relaxed);
                }
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("daemon_cdhash_mismatch"));
        assert_eq!(error.detail["expected_cdhash"], json!("aaaaaaaaaaaaaaaa"));
        assert_eq!(error.detail["found_cdhash"], json!("bbbbbbbbbbbbbbbb"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    /// A respawn whose job disappears with no sign of a stop (Codex l2r1 #3:
    /// after a re-register's landed bootstrap the same reads are a stop, see
    /// `a_frozen_bootout_of_the_restarted_job_is_not_healed`).
    #[tokio::test]
    async fn a_removed_job_is_bootstrapped_once_then_fails_with_agent_removed() {
        let socket = FakeSocket::new(vec![
            Exchange::status(same_binary_status(OLD_PID, None)),
            Exchange::status(same_binary_status(OLD_PID, None)).followed_by(Exchange::drain(
                json!({"on":true,"ttl_s":120}),
                Some(ok(json!({"lease_id":"gone"}))),
            )),
            Exchange::status(same_binary_status(OLD_PID, Some("gone"))),
            seal_restart("gone", Some(ok(json!({})))),
            Exchange::disconnected_status(),
            Exchange::disconnected_status(),
            Exchange::disconnected_status(),
            Exchange::disconnected_status(),
        ]);
        // Two drain verify probes, then four unloaded probes while waiting.
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, 0, 0], &[false; 2]);
        let error = same_binary_bundle()
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("agent_removed"));
        assert_eq!(*service.trace.lock().unwrap(), ["bootstrap"]);
    }

    #[tokio::test]
    async fn busy_drain_shows_work_renews_at_thirty_seconds_and_cancels() {
        let mut busy = status(OLD_PID, OLD_VERSION, Some("first"));
        let confirm = json!({"method":"publish", "phase":"confirming", "repo":"tool", "started_at":"2026-11-17T17:00:00Z"});
        let hold = json!({"repo":"tool", "method":"fetch", "session":null, "since":"2026-11-17T17:00:00Z", "origin":"background"});
        let background = json!({"kind":"repo_lock", "repo":"tool", "method":"fetch", "session":null, "since":"2026-11-17T17:00:00Z", "configured":true});
        let mut request = confirm.clone();
        request["kind"] = json!("request");
        busy["inflight"] = json!([confirm]);
        busy["holds"] = json!([hold, {"origin":"request"}]);
        let mut background_only = busy.clone();
        background_only["inflight"] = json!([]);
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            Exchange::status(busy.clone()),
            Exchange::status(busy),
            Exchange::drain(
                json!({"on":true,"ttl_s":120,"lease_id":"first"}),
                Some(ok(json!({"lease_id":"first"}))),
            ),
            Exchange::status(background_only),
            cancel("first"),
        ]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| {
                match &state {
                    UpdateState::Draining { inflight, .. } if !inflight.is_empty() => {
                        clock.elapsed.store(29, Ordering::Relaxed);
                    }
                    UpdateState::Draining { .. } => {
                        assert_eq!(clock.elapsed.load(Ordering::Relaxed), 30);
                        assert!(controller.request_cancel());
                    }
                    _ => {}
                }
                events.push(state);
            })
            .await
            .unwrap();
        socket.finish(&service);
        assert_eq!(
            events,
            [
                UpdateState::Draining {
                    inflight: vec![request.clone()],
                    background: vec![background.clone()],
                    blockers: vec![request, background.clone()],
                    waited_s: 0,
                    hidden: false,
                },
                UpdateState::Draining {
                    inflight: vec![],
                    background: vec![background.clone()],
                    blockers: vec![background],
                    waited_s: 30,
                    hidden: false,
                },
                UpdateState::Cancelled,
            ]
        );
        assert!(!controller.request_cancel());
    }

    /// A status whose daemon computes its own seal check.
    fn with_seal_check(mut status: Value, blockers: Value) -> Value {
        status["features"] = json!([DRAIN_FEATURE, "daemon.seal_check"]);
        status["seal_check"] = json!({
            "idle": blockers.as_array().unwrap().is_empty(),
            "blockers": blockers,
            "more": 0,
        });
        status
    }

    fn du_scan_since(started_at: &str) -> Value {
        json!({"kind": "background_pass", "name": "du_scan", "started_at": started_at})
    }

    fn renew(id: &str) -> Exchange {
        Exchange::drain(
            json!({"on":true,"ttl_s":120,"lease_id":id}),
            Some(ok(json!({"lease_id":id}))),
        )
    }

    /// The exchanges of a drain that never idles, one status per fake second,
    /// until the ceiling at 180 s: a lease at 0 s, renewed every 30 s, and
    /// optionally lost and re-acquired at `reacquire_at`.
    fn never_idle_script(reacquire_at: Option<u64>) -> (Vec<Exchange>, &'static str) {
        let poll = |lease: &str| {
            Exchange::status(with_seal_check(
                status(OLD_PID, OLD_VERSION, Some(lease)),
                json!([du_scan_since("2026-11-17T17:00:00Z")]),
            ))
        };
        let mut script = vec![old(None), acquire("first")];
        let (mut lease, mut renew_at, mut e, mut reacquired) = ("first", 30, 0, false);
        loop {
            if reacquire_at == Some(e) && !reacquired {
                script.push(old(None));
                script.push(acquire("second"));
                (lease, renew_at, reacquired) = ("second", e + 30, true);
                continue;
            }
            script.push(poll(lease));
            if e >= renew_at {
                script.push(renew(lease));
                renew_at = e + 30;
                continue;
            }
            if e >= 180 {
                break;
            }
            e += 1;
        }
        script.push(cancel(lease));
        (script, lease)
    }

    /// A daemon with the soft phase (`daemon.drain_prepare`) and its own seal check.
    fn soft(blockers: Value) -> Value {
        let mut status = with_seal_check(status(OLD_PID, OLD_VERSION, None), blockers);
        status["features"]
            .as_array_mut()
            .unwrap()
            .push(json!(strata_client::DRAIN_PREPARE_FEATURE));
        status
    }

    fn prepare(on: bool) -> Exchange {
        Exchange::drain(
            strata_client::drain_prepare_params(on),
            Some(ok(json!({"preparing": on}))),
        )
    }

    #[tokio::test]
    async fn soft_phase_waits_for_quiet_without_a_lease_then_seals() {
        let busy = json!([du_scan_since("1970-01-01T00:00:00Z")]);
        let socket = FakeSocket::new(vec![
            Exchange::status(soft(busy.clone())),
            // Soft phase: no lease, writes still run; poll until quiet.
            prepare(true),
            Exchange::status(soft(busy)),
            Exchange::status(soft(json!([]))),
            // Hard phase: lease, seal at once.
            acquire("after-soft"),
            old(Some("after-soft")),
            seal("after-soft", Some(ok(json!({})))),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, NEW_PID], &[false; 2]);
        // The scan has run for 21 minutes: it is asked to pause, not refused.
        let clock = FakeClock::new();
        clock.elapsed.store(21 * 60, Ordering::Relaxed);
        let mut events = Vec::new();
        bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        socket.finish(&service);
        assert!(
            matches!(
                events.first(),
                Some(UpdateState::Draining { waited_s: 0, .. })
            ),
            "{events:?}"
        );
        assert!(events.contains(&UpdateState::Stopping));
        assert_eq!(events.last(), Some(&UpdateState::Done));
    }

    #[tokio::test]
    async fn soft_phase_has_no_ceiling_and_a_cancel_ends_it_without_a_lease() {
        let busy = json!([du_scan_since("1970-01-01T00:00:00Z")]);
        let mut script = vec![Exchange::status(soft(busy.clone()))];
        for e in 0..=400u64 {
            if e % 30 == 0 {
                script.push(prepare(true));
            }
            script.push(Exchange::status(soft(busy.clone())));
        }
        // No lease was ever taken; the soft phase is ended.
        script.push(prepare(false));
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let controller = bundle(BUNDLE_VERSION, 7);
        let mut events = Vec::new();
        controller
            .run(&target, None, &FakeClock::new(), &mut |state| {
                if let UpdateState::Draining { waited_s, .. } = &state
                    && *waited_s >= 400
                {
                    assert!(controller.request_cancel());
                }
                events.push(state);
            })
            .await
            .unwrap();
        socket.finish(&service);
        // Past 3 minutes is not a timeout: only the cancel ends it.
        assert_eq!(events.last(), Some(&UpdateState::Cancelled));
    }

    /// The feature list of a 0.3.4 / 0.3.5 daemon: no pause method beyond
    /// `drain{prepare}`.
    fn old_daemon(blockers: Value) -> Value {
        let mut status = with_seal_check(status(OLD_PID, OLD_VERSION, None), blockers);
        status["features"] = json!([
            "old_tree.yield",
            "daemon.drain",
            "daemon.handover",
            "daemon.seal_check",
            "du.checkouts",
            "daemon.socket_activation",
            "daemon.hold_exit",
            "daemon.drain_prepare",
            "daemon.sock",
            "daemon.lock"
        ]);
        status
    }

    #[tokio::test]
    async fn an_old_daemon_pauses_its_scan_and_waits_for_a_push_with_no_ceiling() {
        // The dsgnmac2 case: a size scan 75 minutes old and a push an hour old.
        let scan = du_scan_since("1970-01-01T00:00:00Z");
        let push = json!({"kind": "request", "method": "push", "phase": "locked",
            "repo": "staff-api", "started_at": "1970-01-01T00:15:00Z"});
        let both = json!([scan, push.clone()]);
        let mut script = vec![Exchange::status(old_daemon(both.clone()))];
        for e in 0..=300u64 {
            if e % 30 == 0 {
                script.push(prepare(true));
            }
            // The scan yields to `drain{prepare}` within a few polls; the
            // push runs to its end.
            let blockers = match e {
                0..5 => both.clone(),
                5..300 => json!([push.clone()]),
                _ => json!([]),
            };
            script.push(Exchange::status(old_daemon(blockers)));
        }
        script.extend([
            acquire("after-soft"),
            old(Some("after-soft")),
            seal("after-soft", Some(ok(json!({})))),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, NEW_PID], &[false; 2]);
        let clock = FakeClock::new();
        clock.elapsed.store(75 * 60, Ordering::Relaxed);
        let mut events = Vec::new();
        bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        socket.finish(&service);
        let waiting_on_push = events.iter().any(|e| {
            matches!(e, UpdateState::Draining { blockers, waited_s, .. }
                if *waited_s >= 200 && blockers.len() == 1 && blockers[0]["method"] == "push")
        });
        assert!(
            waiting_on_push,
            "the push is shown while it runs: {events:?}"
        );
        assert!(events.contains(&UpdateState::Stopping));
        assert_eq!(events.last(), Some(&UpdateState::Done));
    }

    #[tokio::test]
    async fn precheck_refuses_a_confirming_request_before_the_soft_phase() {
        let waiting = json!([{"kind": "request", "method": "rm", "phase": "confirming",
            "started_at": "1970-01-01T00:00:00Z"}]);
        // No prepare and no acquire.
        let socket = FakeSocket::new(vec![Exchange::status(soft(waiting))]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("daemon_busy"));
    }

    #[tokio::test]
    async fn precheck_refuses_long_blocker_without_acquiring_lease() {
        let long = with_seal_check(
            status(OLD_PID, OLD_VERSION, None),
            json!([du_scan_since("1970-01-01T00:00:00Z")]),
        );
        // The script has no acquire and no drain exchange: any lease would fail it.
        let socket = FakeSocket::new(vec![Exchange::status(long)]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let clock = FakeClock::new();
        clock.elapsed.store(1_000, Ordering::Relaxed);
        let mut events = Vec::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.code, Code::Busy.as_str());
        assert_eq!(error.reason(), Some("daemon_busy"));
        assert_eq!(error.detail["blockers"][0]["name"], "du_scan");
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn draining_progress_carries_daemon_blockers() {
        let pass = du_scan_since("2026-11-17T17:00:00Z");
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            Exchange::status(with_seal_check(
                status(OLD_PID, OLD_VERSION, Some("first")),
                json!([pass.clone()]),
            )),
            cancel("first"),
        ]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let controller = bundle(BUNDLE_VERSION, 7);
        let mut events = Vec::new();
        controller
            .run(&target, None, &FakeClock::new(), &mut |state| {
                if matches!(state, UpdateState::Draining { .. }) {
                    assert!(controller.request_cancel());
                }
                events.push(state);
            })
            .await
            .unwrap();
        socket.finish(&service);
        assert_eq!(
            events,
            [
                UpdateState::Draining {
                    inflight: vec![],
                    background: vec![],
                    blockers: vec![pass],
                    waited_s: 0,
                    hidden: false,
                },
                UpdateState::Cancelled,
            ]
        );
    }

    #[tokio::test]
    async fn drain_times_out_after_three_minutes_and_releases_lease() {
        let (script, lease) = never_idle_script(None);
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let mut events = Vec::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |state| {
                events.push(state)
            })
            .await
            .unwrap_err();
        // The last exchange is the lease's cancel.
        socket.finish(&service);
        assert_eq!(lease, "first");
        assert_eq!(error.code, Code::Busy.as_str());
        assert_eq!(error.reason(), Some("drain_timeout"));
        assert_eq!(error.detail["blockers"][0]["name"], "du_scan");
        assert_eq!(error.detail["waited_s"], 180);
        assert!(matches!(
            events.iter().rev().nth(1),
            Some(UpdateState::Draining { waited_s: 180, .. })
        ));
        assert_eq!(events.last(), Some(&UpdateState::Idle));
    }

    #[tokio::test]
    async fn lease_reacquire_does_not_reset_drain_ceiling() {
        // The lease is gone at 100 s and taken again. The ceiling still counts
        // from the first lease, so it ends at 180 s and cancels the second.
        let (script, lease) = never_idle_script(Some(100));
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(lease, "second");
        assert_eq!(error.reason(), Some("drain_timeout"));
        assert_eq!(error.detail["waited_s"], 180);
    }

    #[tokio::test]
    async fn retries_lease_loss_and_not_idle_then_verifies_respawn() {
        let mut before_respawn = status(45, BUNDLE_VERSION, None);
        before_respawn["started"] = json!("2026-11-17T16:00:00Z");
        let script = vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(refused("lease_lost"))),
            old(None),
            acquire("second"),
            old(Some("second")),
            seal("second", Some(refused("not_idle"))),
            old(Some("second")),
            seal("second", Some(ok(json!({})))),
            Exchange::disconnected_status(),
            old(None),
            Exchange::status(before_respawn),
            Exchange::status(status(43, BUNDLE_VERSION, None)),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ];
        let stopping = Arc::new(AtomicU64::new(0));
        let observed_stopping = stopping.clone();
        let mut seals = 0;
        let socket = FakeSocket::with_request_hook(script, move |request| {
            if request["params"]["seal"] == true {
                seals += 1;
                assert_eq!(observed_stopping.load(Ordering::SeqCst), seals);
            }
        });
        let (target, service) = socket.target(
            &[
                OLD_PID, OLD_PID, OLD_PID, OLD_PID, 0, 0, 0, NEW_PID, NEW_PID,
            ],
            &[false; 4],
        );
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| {
                if state == UpdateState::Stopping {
                    stopping.fetch_add(1, Ordering::SeqCst);
                    assert!(!controller.request_cancel());
                }
                events.push(state);
            })
            .await
            .unwrap();
        socket.finish(&service);
        assert!(matches!(
            events.as_slice(),
            [
                UpdateState::Draining { hidden: false, .. },
                UpdateState::Stopping,
                UpdateState::Draining { hidden: false, .. },
                UpdateState::Stopping,
                UpdateState::Draining { hidden: false, .. },
                // A legacy status showed nothing and the seal said not_idle.
                UpdateState::Draining { hidden: true, .. },
                UpdateState::Stopping,
                UpdateState::StartingDaemon,
                UpdateState::WaitingDaemon { .. },
                UpdateState::Done
            ]
        ));
    }

    #[tokio::test]
    async fn refuses_older_bundle_or_unacknowledged_migration_before_acquire() {
        for (version, schema, reason) in [
            ("0.3.9", 7, "older_bundled_daemon"),
            (BUNDLE_VERSION, 8, "schema_acknowledgement_required"),
        ] {
            let socket = FakeSocket::new(vec![old(None)]);
            let (target, service) = socket.target(&[OLD_PID], &[false]);
            let mut events = Vec::new();
            let error = bundle(version, schema)
                .run(&target, None, &FakeClock::new(), &mut |state| {
                    events.push(state)
                })
                .await
                .unwrap_err();
            socket.finish(&service);
            assert_eq!(error.reason(), Some(reason));
            assert!(events.is_empty(), "preflight refusal emitted {events:?}");
        }
    }

    #[tokio::test]
    async fn refuses_unsupported_daemon_and_disabled_label() {
        let mut unsupported = status(OLD_PID, OLD_VERSION, None);
        unsupported["features"] = json!(["daemon_status.activity"]);
        for (exchange, disabled, reason) in [
            (Exchange::status(unsupported), &[][..], "daemon_too_old"),
            (old(None), &[true][..], "agent_disabled"),
        ] {
            let socket = FakeSocket::new(vec![exchange]);
            let (target, service) = socket.target(&[], disabled);
            let error = bundle(BUNDLE_VERSION, 7)
                .run(&target, None, &FakeClock::new(), &mut |_| {})
                .await
                .unwrap_err();
            socket.finish(&service);
            assert_eq!(error.reason(), Some(reason));
        }
    }

    #[tokio::test]
    async fn checks_identity_and_existing_lease_on_the_acquisition_connection() {
        for (peer, reason) in [
            (
                status(NEW_PID, OLD_VERSION, None),
                "daemon_identity_changed",
            ),
            (status(OLD_PID, OLD_VERSION, Some("foreign")), "draining"),
        ] {
            let socket = FakeSocket::new(vec![old(None), Exchange::status(peer)]);
            let (target, service) = socket.target(&[OLD_PID], &[false]);
            let mut events = Vec::new();
            let error = bundle(BUNDLE_VERSION, 7)
                .run(&target, None, &FakeClock::new(), &mut |state| {
                    events.push(state)
                })
                .await
                .unwrap_err();
            socket.finish(&service);
            assert_eq!(error.reason(), Some(reason));
            assert!(events.is_empty());
        }
    }

    #[tokio::test]
    async fn rechecks_disabled_label_and_releases_lease_before_seal() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            cancel("first"),
        ]);
        let (target, service) = socket.target(&[OLD_PID], &[false, true]);
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.reason(), Some("agent_disabled"), "{error:?}");
        socket.finish(&service);
    }

    #[tokio::test]
    async fn requires_loaded_restart_policy_before_draining_and_again_before_sealing() {
        for (before_seal, policy) in [
            (false, ""),
            (false, "\tproperties = keepalive\n"),
            (
                false,
                "\tenvironment = {\n\t\tsemaphores = {\n\t\t\tsuccessful exit => 0\n\t\t}\n\t}\n",
            ),
            (true, "\tsemaphores = {\n\t\tsuccessful exit => 1\n\t}\n"),
        ] {
            let mut script = vec![old(None)];
            if before_seal {
                script.extend([acquire("first"), old(Some("first")), cancel("first")]);
            }
            let socket = FakeSocket::new(script);
            let probes = 1 + usize::from(before_seal);
            let (target, service) = socket.target(&[OLD_PID; 2][..probes], &[false; 2][..probes]);
            if !before_seal {
                *service.policy.lock().unwrap() = policy;
            }
            let mut events = Vec::new();
            let error = bundle(BUNDLE_VERSION, 7)
                .run(&target, None, &FakeClock::new(), &mut |state| {
                    if matches!(&state, UpdateState::Draining { .. }) {
                        *service.policy.lock().unwrap() = policy;
                    }
                    events.push(state);
                })
                .await
                .unwrap_err();
            socket.finish(&service);
            assert_eq!(error.reason(), Some("agent_keepalive_mismatch"));
            if before_seal {
                assert!(matches!(
                    events.as_slice(),
                    [UpdateState::Draining { .. }, UpdateState::Idle]
                ));
            } else {
                assert!(events.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn cancel_during_unacknowledged_acquisition_preserves_unknown() {
        let controller = Arc::new(bundle(BUNDLE_VERSION, 7));
        let cancel_controller = controller.clone();
        let socket = FakeSocket::with_request_hook(
            vec![
                old(None),
                old(None).followed_by(Exchange::drain(json!({"on":true,"ttl_s":120}), None)),
            ],
            move |request| {
                if request["method"] == "drain" {
                    assert!(cancel_controller.request_cancel());
                }
            },
        );
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let mut events = Vec::new();
        let error = controller
            .run(&target, None, &FakeClock::new(), &mut |state| {
                events.push(state)
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.code, Code::Unknown.as_str());
        assert_eq!(error.reason(), Some("drain_release_unconfirmed"));
        assert_eq!(
            error.detail["acquire_error"]["detail"]["reason"],
            "socket_closed"
        );
        assert!(matches!(events.as_slice(), [UpdateState::Draining { .. }]));
    }

    #[tokio::test]
    async fn lost_replacement_lease_reply_keeps_cleanup_uncertain_without_release() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(refused("lease_lost"))),
            old(None),
            old(None).followed_by(Exchange::drain(json!({"on":true,"ttl_s":120}), None)),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID], &[false; 2]);
        let mut events = Vec::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &FakeClock::new(), &mut |state| {
                events.push(state)
            })
            .await
            .unwrap_err();
        // The fake socket would reject any release or additional acquire.
        socket.finish(&service);
        assert_eq!(error.code, Code::Unknown.as_str());
        assert_eq!(error.reason(), Some("drain_release_unconfirmed"));
        assert_eq!(
            error.detail["acquire_error"]["detail"]["reason"],
            "socket_closed"
        );
        assert!(matches!(events.last(), Some(UpdateState::Draining { .. })));
        assert!(!events.contains(&UpdateState::Idle));
    }

    #[tokio::test]
    async fn cancel_rejects_a_success_reply_without_a_data_object() {
        for reply in [
            json!({"ok": true}),
            json!({"ok": true, "data": null}),
            json!({"ok": true, "data": []}),
        ] {
            let socket = FakeSocket::new(vec![
                old(None),
                acquire("first"),
                old(Some("first")),
                Exchange {
                    reply: FakeReply::Envelope(reply),
                    ..cancel("first")
                },
            ]);
            let (target, service) = socket.target(&[OLD_PID], &[false]);
            let controller = bundle(BUNDLE_VERSION, 7);
            let mut events = Vec::new();
            let result = controller
                .run(&target, None, &FakeClock::new(), &mut |state| {
                    if matches!(state, UpdateState::Draining { .. }) {
                        assert!(controller.request_cancel());
                    }
                    events.push(state);
                })
                .await;
            socket.finish(&service);
            let error = result.unwrap_err();
            assert_eq!(error.code, Code::Unknown.as_str());
            assert_eq!(error.reason(), Some("drain_release_unconfirmed"));
            assert_eq!(
                error.detail["release_error"]["detail"]["reason"],
                "rpc_failed"
            );
            assert!(matches!(events.as_slice(), [UpdateState::Draining { .. }]));
        }
    }

    #[tokio::test]
    async fn a_failed_status_poll_releases_the_lease_even_if_cancel_arrives_during_the_poll() {
        for cancel_during_poll in [false, true] {
            let controller = Arc::new(bundle(BUNDLE_VERSION, 7));
            let cancel_controller = controller.clone();
            let mut polls = 0;
            let socket = FakeSocket::with_request_hook(
                vec![
                    old(None),
                    acquire("first"),
                    Exchange::disconnected_status(),
                    cancel("first"),
                ],
                move |request| {
                    if request["method"] == "daemon_status" {
                        polls += 1;
                        if polls == 3 && cancel_during_poll {
                            assert!(cancel_controller.request_cancel());
                        }
                    }
                },
            );
            let (target, service) = socket.target(&[OLD_PID], &[false]);
            let mut events = Vec::new();
            let result = controller
                .run(&target, None, &FakeClock::new(), &mut |state| {
                    events.push(state)
                })
                .await;
            socket.finish(&service);
            if cancel_during_poll {
                result.unwrap();
                assert_eq!(events, [UpdateState::Cancelled]);
            } else {
                assert_eq!(result.unwrap_err().reason(), Some("daemon_down"));
                assert!(events.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn definite_seal_refusal_preserves_refusal_and_reports_unconfirmed_release() {
        let release = |reply| Exchange::drain(json!({"on":false,"lease_id":"first"}), reply);
        for (reply, refusal_reason) in [
            (refused("seal_refused"), "seal_refused"),
            (
                json!({"ok": false, "error": {"rpc": "Failed", "message": "invalid params"}}),
                "rpc_failed",
            ),
        ] {
            for (releases, release_error_reason) in [
                (vec![cancel("first")], None),
                (
                    vec![release(None), release(Some(refused("lease_lost")))],
                    None,
                ),
                (vec![release(None), release(None)], Some("socket_closed")),
                (
                    vec![release(Some(refused("release_failed")))],
                    Some("release_failed"),
                ),
            ] {
                let mut script = vec![
                    old(None),
                    acquire("first"),
                    old(Some("first")),
                    seal("first", Some(reply.clone())),
                ];
                script.extend(releases);
                let socket = FakeSocket::new(script);
                let (target, service) = socket.target(&[OLD_PID, OLD_PID], &[false; 2]);
                let mut events = Vec::new();
                let result = bundle(BUNDLE_VERSION, 7)
                    .run(&target, None, &FakeClock::new(), &mut |state| {
                        events.push(state)
                    })
                    .await;
                socket.finish(&service);
                let error = result.unwrap_err();
                let [
                    UpdateState::Draining { .. },
                    UpdateState::Stopping,
                    terminal,
                ] = events.as_slice()
                else {
                    panic!("unexpected progress: {events:?}");
                };
                if let Some(reason) = release_error_reason {
                    assert_eq!(error.code, Code::Unknown.as_str());
                    assert_eq!(error.reason(), Some("drain_release_unconfirmed"));
                    assert_eq!(error.detail["refusal"]["detail"]["reason"], refusal_reason);
                    assert_eq!(error.detail["release_error"]["detail"]["reason"], reason);
                    assert!(matches!(terminal, UpdateState::Draining { .. }));
                } else {
                    assert_eq!(error.reason(), Some(refusal_reason));
                    assert_eq!(*terminal, UpdateState::Idle);
                }
            }
        }
    }

    #[tokio::test]
    async fn releases_lease_if_bundle_is_replaced_with_an_older_version_during_drain() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            cancel("first"),
        ]);
        let (target, service) = socket.target(&[OLD_PID], &[false]);
        let versions = Mutex::new([BUNDLE_VERSION, "0.3.9"].into_iter());
        let controller = RestartController::new(move |_| {
            let version = versions.lock().unwrap().next().unwrap();
            Ok(RestartBundle {
                daemon_version_output: format!("git-stratad {version}"),
                store_schema: 7,
                cdhash: None,
            })
        });
        let error = controller
            .run(&target, None, &FakeClock::new(), &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("older_bundled_daemon"));
    }

    #[tokio::test]
    async fn unverified_seal_reply_observes_respawn_without_replaying_or_releasing() {
        let mut wrong_id = ok(json!({}));
        wrong_id["id"] = json!("unrelated");
        let mut missing_ok = refused("not_idle");
        missing_ok.as_object_mut().unwrap().remove("ok");
        let mut non_boolean_ok = refused("lease_lost");
        non_boolean_ok["ok"] = json!("false");
        for reply in [
            FakeReply::Disconnect,
            FakeReply::Raw("{malformed json}"),
            FakeReply::Envelope(wrong_id),
            FakeReply::Envelope(json!({"ok": false, "error": {"rpc": "Unrecognized"}})),
            FakeReply::Envelope(missing_ok),
            FakeReply::Envelope(non_boolean_ok),
        ] {
            let socket = FakeSocket::new(vec![
                old(None),
                acquire("first"),
                old(Some("first")),
                Exchange {
                    reply,
                    ..seal("first", None)
                },
                Exchange::disconnected_status(),
                Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
            ]);
            let (target, service) =
                socket.target(&[OLD_PID, OLD_PID, 0, 0, 0, NEW_PID], &[false; 2]);
            let mut events = Vec::new();
            bundle(BUNDLE_VERSION, 7)
                .run(&target, None, &FakeClock::new(), &mut |state| {
                    events.push(state)
                })
                .await
                .unwrap();
            socket.finish(&service);
            assert_eq!(events.last(), Some(&UpdateState::Done));
        }
    }

    #[tokio::test]
    async fn seal_acknowledgement_time_counts_towards_restart_budget() {
        for reply in [Some(ok(json!({}))), None] {
            let acknowledgement_lost = reply.is_none();
            let clock = Arc::new(FakeClock::new());
            let socket_clock = clock.clone();
            let mut script = vec![
                old(None),
                acquire("first"),
                old(Some("first")),
                seal("first", reply),
            ];
            script.extend((0..145).map(|_| old(None)));
            let socket = FakeSocket::with_request_hook(script, move |request| {
                if request["params"]["seal"] == true {
                    socket_clock.elapsed.fetch_add(5, Ordering::Relaxed);
                }
            });
            let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
            let mut events = Vec::new();
            let error = bundle(BUNDLE_VERSION, 7)
                .run(&target, None, &*clock, &mut |state| events.push(state))
                .await
                .unwrap_err();
            socket.finish(&service);
            assert_eq!(clock.elapsed.load(Ordering::Relaxed), 150);
            assert_eq!(
                error.reason(),
                Some(if acknowledgement_lost {
                    "socket_closed"
                } else {
                    "restart_timeout"
                })
            );
            assert_eq!(
                events.last(),
                Some(&UpdateState::DaemonFailed {
                    reason: "restart_timeout".into()
                })
            );
        }
    }

    /// The requests of a restart up to its accepted seal.
    fn sealed() -> Vec<Exchange> {
        vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(ok(json!({})))),
        ]
    }

    /// The first start of v0.3.15 migrates the store and answers `starting`
    /// until it has finished: a slow start is not a failed restart.
    #[tokio::test]
    async fn time_spent_starting_does_not_use_up_the_restart_budget() {
        let mut script = sealed();
        script.extend((0..200).map(|_| starting()));
        script.push(Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)));
        let socket = FakeSocket::new(script);
        let mut pids = vec![OLD_PID, OLD_PID, 0, 0];
        pids.extend([NEW_PID; 201]);
        let (target, service) = socket.target(&pids, &[false; 2]);
        let clock = FakeClock::new();
        let mut events = Vec::new();
        bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        socket.finish(&service);
        assert_eq!(clock.elapsed.load(Ordering::Relaxed), 200);
        assert_eq!(events.last(), Some(&UpdateState::Done));
        assert!(events.contains(&UpdateState::WaitingStartup {
            stage: Some(STAGE.into())
        }));
    }

    /// The `starting` answers are free; silence after them is not.
    #[tokio::test]
    async fn a_daemon_that_stops_answering_after_starting_uses_up_the_budget() {
        let mut script = sealed();
        script.extend((0..100).map(|_| starting()));
        // The last answer comes at 99 s: silent polls from 100 s to 248 s.
        script.extend((0..149).map(|_| Exchange::disconnected_status()));
        let socket = FakeSocket::new(script);
        let mut pids = vec![OLD_PID, OLD_PID, 0, 0];
        pids.extend([NEW_PID; 249]);
        let (target, service) = socket.target(&pids, &[false; 2]);
        let clock = FakeClock::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |_| {})
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("restart_timeout"));
        assert_eq!(clock.elapsed.load(Ordering::Relaxed), 249);
    }

    /// The cap ends the wait as still starting, not as a failure, and the
    /// next Restart finishes it like one that waited on the prompt.
    #[tokio::test]
    async fn a_daemon_still_starting_at_the_cap_leaves_the_restart_pending() {
        let cap = STARTING_CAP.as_secs();
        let mut script = sealed();
        // Up to the cap, then one more for the second click.
        script.extend((0..cap + 1).map(|_| starting()));
        script.push(Exchange::disconnected_status());
        script.push(Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)));
        let socket = FakeSocket::new(script);
        let mut pids = vec![OLD_PID, OLD_PID, 0, 0];
        // One read per poll, one at the cap and one per click.
        pids.extend(vec![NEW_PID; cap as usize + 4]);
        let (target, service) = socket.target(&pids, &[false; 2]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        let still = UpdateState::StartupPending {
            stage: Some(STAGE.into()),
        };
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        assert_eq!(clock.elapsed.load(Ordering::Relaxed), cap);
        assert_eq!(events.last(), Some(&still));
        assert_eq!(
            crate::update::registration::read_stamp(&target.login_home),
            None,
            "no stamp while pending"
        );
        let trace = service.trace.lock().unwrap().clone();
        // Still starting, then a read that tells nothing, then serving.
        for expected in [still.clone(), still, UpdateState::Done] {
            let mut again = Vec::new();
            controller
                .run(&target, None, &clock, &mut |state| again.push(state))
                .await
                .unwrap();
            assert_eq!(again, [expected]);
        }
        assert_eq!(*service.trace.lock().unwrap(), trace, "no second restart");
        assert!(controller.pending.lock().unwrap().is_none());
        socket.finish(&service);
    }

    /// peilin's decision (2026-12-02), Codex r3 #4, mythos slice 14: the
    /// permission wait is bounded. At the deadline, with launchd's new
    /// process verified, the restart ends PermissionPending (no stamp); while
    /// the prompt is still open another click says so again; once access is
    /// allowed, one more click finishes without a second restart.
    #[tokio::test]
    async fn a_permission_wait_ends_the_restart_as_pending_at_the_deadline() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(ok(json!({})))),
            permission_status(),
            // Second click: the prompt is still open.
            permission_status(),
            // Third click: access allowed, the new daemon serves.
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let (target, service) = socket.target(
            // One read of the job at the deadline and on the second click
            // (Codex l2r2 #7: the ownership check carries the PID).
            &[OLD_PID, OLD_PID, 0, 0, NEW_PID, NEW_PID, NEW_PID],
            &[false; 2],
        );
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| {
                if state == UpdateState::WaitingPermission {
                    clock.elapsed.fetch_add(175, Ordering::Relaxed);
                }
                events.push(state);
            })
            .await
            .unwrap();
        assert!(
            clock.elapsed.load(Ordering::Relaxed) < 180,
            "never suspended"
        );
        assert!(matches!(
            events.as_slice(),
            [
                UpdateState::Draining { .. },
                UpdateState::Stopping,
                UpdateState::StartingDaemon,
                UpdateState::WaitingDaemon { .. },
                UpdateState::WaitingPermission,
                UpdateState::PermissionPending,
            ]
        ));
        assert_eq!(
            crate::update::registration::read_stamp(&target.login_home),
            None,
            "no stamp while pending"
        );
        let trace = service.trace.lock().unwrap().clone();
        let mut again = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| again.push(state))
            .await
            .unwrap();
        assert_eq!(again, [UpdateState::PermissionPending]);
        let mut last = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| last.push(state))
            .await
            .unwrap();
        assert_eq!(last, [UpdateState::Done]);
        assert_eq!(
            *service.trace.lock().unwrap(),
            trace,
            "finishing changes nothing in launchd"
        );
        assert!(controller.pending.lock().unwrap().is_none());
        socket.finish(&service);
    }

    /// A pending restart whose process is gone (or replaced) is forgotten:
    /// that click runs a normal restart.
    #[tokio::test]
    async fn a_pending_restart_still_requires_the_verified_job() {
        let socket = FakeSocket::new(vec![
            // The pending process no longer answers: an old daemon serves.
            Exchange::status(status(OLD_PID, OLD_VERSION, None)),
            // ... so this click is a normal restart.
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(ok(json!({})))),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, NEW_PID], &[false; 2]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        *controller.pending.lock().unwrap() = Some(pending_restart());
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        assert_eq!(events.last(), Some(&UpdateState::Done));
        assert!(
            events.contains(&UpdateState::Stopping),
            "a real restart ran"
        );
        assert!(controller.pending.lock().unwrap().is_none());
        socket.finish(&service);
    }

    /// The permission wait spends the same 150 s budget: a wrong version
    /// after it times out at the original deadline.
    #[tokio::test]
    async fn the_restart_budget_is_never_suspended() {
        let mut script = vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(ok(json!({})))),
            permission_status(),
        ];
        script.extend((0..30).map(|_| Exchange::status(status(NEW_PID, OLD_VERSION, None))));
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
        let clock = FakeClock::new();
        let mut events = Vec::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |state| {
                if state == UpdateState::WaitingPermission {
                    clock.elapsed.fetch_add(119, Ordering::Relaxed);
                }
                events.push(state);
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("daemon_version_mismatch"));
        assert!(clock.elapsed.load(Ordering::Relaxed) <= 151);
        assert!(events.contains(&UpdateState::WaitingPermission));
    }

    #[tokio::test]
    async fn wrong_version_times_out_at_the_original_deadline_after_permission() {
        let mut script = vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(ok(json!({})))),
            permission_status(),
        ];
        // The permission poll spends a second of the budget (never suspended).
        script.extend((0..29).map(|_| Exchange::status(status(NEW_PID, OLD_VERSION, None))));
        let socket = FakeSocket::new(script);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0], &[false; 2]);
        let clock = FakeClock::new();
        let mut events = Vec::new();
        let error = bundle(BUNDLE_VERSION, 7)
            .run(&target, None, &clock, &mut |state| {
                if matches!(state, UpdateState::WaitingDaemon { .. })
                    && clock.elapsed.load(Ordering::Relaxed) == 0
                {
                    clock.elapsed.store(120, Ordering::Relaxed);
                }
                events.push(state);
            })
            .await
            .unwrap_err();
        socket.finish(&service);
        assert_eq!(error.reason(), Some("daemon_version_mismatch"));
        // The original 150 s deadline.
        assert_eq!(clock.elapsed.load(Ordering::Relaxed), 150);
        assert!(events.contains(&UpdateState::WaitingPermission));
        assert_eq!(
            events.last(),
            Some(&UpdateState::DaemonFailed {
                reason: "daemon_version_mismatch".into()
            })
        );
    }

    fn pending_restart() -> PendingRestart {
        PendingRestart {
            expected_version: BUNDLE_VERSION.into(),
            cdhash: None,
            state: UpdateState::PermissionPending,
        }
    }

    fn status_reply(reply: Value) -> Exchange {
        Exchange {
            reply: FakeReply::Envelope(reply),
            ..Exchange::disconnected_status()
        }
    }

    const STAGE: &str = "Migrating store schema";

    fn starting() -> Exchange {
        let mut reply = refused("starting");
        reply["error"]["detail"]["startup_progress"] = json!({"label": STAGE});
        status_reply(reply)
    }

    /// Codex l2r1 #9: right after access is allowed the pending process
    /// answers `Busy starting`. That keeps the pending restart (never a
    /// second restart of the recovered daemon); the next click finishes.
    #[tokio::test]
    async fn a_post_grant_starting_reply_keeps_the_pending_restart() {
        let socket = FakeSocket::new(vec![
            status_reply(refused("starting")),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let (target, service) = socket.target(&[NEW_PID, NEW_PID], &[]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        *controller.pending.lock().unwrap() = Some(pending_restart());
        let mut first = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| first.push(state))
            .await
            .unwrap();
        assert_eq!(first, [UpdateState::StartupPending { stage: None }]);
        assert!(controller.pending.lock().unwrap().is_some(), "kept");
        let mut second = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| second.push(state))
            .await
            .unwrap();
        assert_eq!(second, [UpdateState::Done]);
        assert!(
            service.trace.lock().unwrap().is_empty(),
            "no launchctl change"
        );
        assert!(controller.pending.lock().unwrap().is_none());
        socket.finish(&service);
    }

    /// Codex l2r1 #9: a transient status failure is inconclusive: the
    /// pending restart survives while launchd still runs the verified job.
    #[tokio::test]
    async fn a_transient_status_error_keeps_the_pending_restart() {
        let socket = FakeSocket::new(vec![Exchange::disconnected_status()]);
        let (target, service) = socket.target(&[NEW_PID], &[]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        *controller.pending.lock().unwrap() = Some(pending_restart());
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        assert_eq!(events, [UpdateState::PermissionPending]);
        assert!(controller.pending.lock().unwrap().is_some());
        assert!(service.trace.lock().unwrap().is_empty());
        socket.finish(&service);
    }

    /// Codex l2r1 #9: launchd respawned the restarted job after access was
    /// allowed: its new process serving the expected build finishes the
    /// restart (positive evidence), with no second restart.
    #[tokio::test]
    async fn a_respawned_job_serving_the_expected_build_finishes_the_pending_restart() {
        let socket = FakeSocket::new(vec![Exchange::status(status(
            NEW_PID + 1,
            BUNDLE_VERSION,
            None,
        ))]);
        let (target, service) = socket.target(&[NEW_PID + 1], &[]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        *controller.pending.lock().unwrap() = Some(pending_restart());
        let mut events = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| events.push(state))
            .await
            .unwrap();
        assert_eq!(events, [UpdateState::Done]);
        assert!(service.trace.lock().unwrap().is_empty());
        socket.finish(&service);
    }

    /// The job is gone (unloaded): positive evidence, the pending restart is
    /// forgotten (a normal restart may run on a later click).
    #[tokio::test]
    async fn an_unloaded_job_forgets_the_pending_restart() {
        let socket = FakeSocket::new(vec![Exchange::disconnected_status()]);
        let (target, service) = socket.target(&[0], &[]);
        let controller = bundle(BUNDLE_VERSION, 7);
        *controller.pending.lock().unwrap() = Some(pending_restart());
        assert!(matches!(
            pending_state(&target, &pending_restart()).await,
            Pending::Gone
        ));
        drop(controller);
        socket.finish(&service);
    }

    /// Codex l2r2 #7: right after access is allowed launchd can show this
    /// app's job loaded between processes (no PID yet). That is not Gone:
    /// the click keeps the pending restart (no fresh drain), the next one
    /// finishes it.
    #[tokio::test]
    async fn a_loaded_job_awaiting_its_pid_keeps_the_pending_restart() {
        let socket = FakeSocket::new(vec![
            Exchange::disconnected_status(),
            Exchange::status(status(NEW_PID, BUNDLE_VERSION, None)),
        ]);
        let (target, service) = socket.target(&[AWAITING_PID, NEW_PID], &[]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        *controller.pending.lock().unwrap() = Some(pending_restart());
        let mut first = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| first.push(state))
            .await
            .unwrap();
        assert_eq!(first, [UpdateState::PermissionPending]);
        assert!(controller.pending.lock().unwrap().is_some(), "kept");
        let mut second = Vec::new();
        controller
            .run(&target, None, &clock, &mut |state| second.push(state))
            .await
            .unwrap();
        assert_eq!(second, [UpdateState::Done]);
        assert!(
            service.trace.lock().unwrap().is_empty(),
            "no launchctl change"
        );
        socket.finish(&service);
    }

    /// Codex l2r2 #7: the prompt was the last conclusive read; a transient
    /// status error at the deadline does not lose it, and the job loaded
    /// between processes (access just allowed) ends the restart pending.
    #[tokio::test]
    async fn a_transient_error_after_the_prompt_still_ends_the_restart_pending() {
        let socket = FakeSocket::new(vec![
            old(None),
            acquire("first"),
            old(Some("first")),
            seal("first", Some(ok(json!({})))),
            permission_status(),
            Exchange::disconnected_status(),
        ]);
        let (target, service) = socket.target(&[OLD_PID, OLD_PID, 0, 0, AWAITING_PID], &[false; 2]);
        let clock = FakeClock::new();
        let controller = bundle(BUNDLE_VERSION, 7);
        let mut events = Vec::new();
        let mut prompted = false;
        controller
            .run(&target, None, &clock, &mut |state| {
                if state == UpdateState::WaitingPermission {
                    prompted = true;
                    clock.elapsed.fetch_add(100, Ordering::Relaxed);
                } else if prompted && matches!(state, UpdateState::WaitingDaemon { .. }) {
                    clock.elapsed.fetch_add(100, Ordering::Relaxed);
                }
                events.push(state);
            })
            .await
            .unwrap();
        assert_eq!(events.last(), Some(&UpdateState::PermissionPending));
        assert!(controller.pending.lock().unwrap().is_some());
        socket.finish(&service);
    }
}
