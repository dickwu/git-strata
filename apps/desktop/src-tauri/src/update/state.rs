//! Update progress sent to the main window (version-upgrade design §4.3).

use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use strata_types::serde_rfc3339;

use super::manifest::UpdateTarget;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available {
        target: UpdateTarget,
    },
    CheckFailed,
    Confirming,
    Downloading {
        /// Percent when the total download size is known.
        pct: Option<u8>,
        /// Bytes received so far.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        received: Option<u64>,
        /// Total bytes, when the response advertised a size.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
    },
    VerifyingBundle,
    Draining {
        /// The daemon's `inflight` entries.
        inflight: Vec<Value>,
        /// Repo-lock holders among the blockers (the dialog's older list).
        background: Vec<Value>,
        /// Everything that blocks a seal, as the daemon's `seal_check` lists
        /// it (or the legacy view for an older daemon).
        #[serde(default)]
        blockers: Vec<Value>,
        /// Seconds since the lease was taken.
        #[serde(default)]
        waited_s: u64,
        /// The seal said `not_idle` while an older daemon's status showed
        /// nothing: there is work this version cannot list.
        #[serde(default)]
        hidden: bool,
    },
    Stopping,
    StopDetail {
        slow: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        close_error: Option<Value>,
    },
    Installing,
    StartingDaemon,
    Relaunching,
    Reconciling,
    WaitingDaemon {
        #[serde(with = "serde_rfc3339")]
        since: SystemTime,
    },
    Done,
    DaemonFailed {
        reason: String,
    },
    WaitingPermission,
    /// The new daemon answers `starting`: it opens and migrates its store or
    /// recovers its sessions. Such time uses up no budget (start_wait.rs).
    WaitingStartup {
        /// The step the daemon names, when it names one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<String>,
    },
    /// Restart only: the budget ran out while the new daemon (launchd's job,
    /// verified) waits on the volume-permission prompt. Terminal and
    /// closable; after the user allows access, Restart again finishes
    /// without another restart (peilin, 2026-12-02; mythos slice 14).
    PermissionPending,
    /// The wait reached its cap while the new daemon still answered
    /// `starting`. Not a failure: terminal, closable and finished later, like
    /// [`Self::PermissionPending`].
    StartupPending {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<String>,
    },
    Cancelled,
    NotStarting,
    InstallFailedUnchanged,
    Restored {
        from: String,
    },
    RestoreFailed,
    CancelBlocked,
    BootoutFailed,
    FenceUncertain,
}

impl UpdateState {
    /// `Draining` with nothing listed yet.
    pub(super) fn draining_empty() -> Self {
        Self::Draining {
            inflight: Vec::new(),
            background: Vec::new(),
            blockers: Vec::new(),
            waited_s: 0,
            hidden: false,
        }
    }

    /// [`Self::WaitingStartup`] when `error` is the daemon's `starting`
    /// answer.
    pub(super) fn waiting_startup(error: &GuiError) -> Option<Self> {
        (error.reason() == Some("starting")).then(|| Self::WaitingStartup {
            stage: error.detail["startup_progress"]["label"]
                .as_str()
                .map(str::to_owned),
        })
    }

    /// How a wait that ends on this state reports it, when that is not a
    /// failure: the daemon goes on without the app.
    pub(super) fn pending(&self) -> Option<Self> {
        match self {
            Self::WaitingPermission => Some(Self::PermissionPending),
            Self::WaitingStartup { stage } => Some(Self::StartupPending {
                stage: stage.clone(),
            }),
            _ => None,
        }
    }
}

/// Durable intents are written before the service or bundle operation they
/// protect. Keep their names stable across app versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TxnPhase {
    Draining,
    /// Hot swap: the daemon is (about to be) held and the job stays loaded.
    Holding,
    Stopping,
    CancelAfterStop,
    Fencing,
    Disabling,
    Bootout,
    Installing,
    Restoring,
    StartingDaemon,
    Relaunching,
    WaitingDaemon,
    WaitingPermission,
    Interrupted,
    Unchanged,
    Restored,
    BootoutFailed,
}

impl TxnPhase {
    const ALL: [Self; 17] = [
        Self::Draining,
        Self::Holding,
        Self::Stopping,
        Self::CancelAfterStop,
        Self::Fencing,
        Self::Disabling,
        Self::Bootout,
        Self::Installing,
        Self::Restoring,
        Self::StartingDaemon,
        Self::Relaunching,
        Self::WaitingDaemon,
        Self::WaitingPermission,
        Self::Interrupted,
        Self::Unchanged,
        Self::Restored,
        Self::BootoutFailed,
    ];

    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|phase| phase.name() == name)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Draining => "draining",
            Self::Holding => "holding",
            Self::Stopping => "stopping",
            Self::CancelAfterStop => "cancel_after_stop",
            Self::Fencing => "fencing",
            Self::Disabling => "disabling",
            Self::Bootout => "bootout",
            Self::Installing => "installing",
            Self::Restoring => "restoring",
            Self::StartingDaemon => "starting_daemon",
            Self::Relaunching => "relaunching",
            Self::WaitingDaemon => "waiting_daemon",
            Self::WaitingPermission => "waiting_permission",
            Self::Interrupted => "interrupted",
            Self::Unchanged => "install_failed_unchanged",
            Self::Restored => "restored",
            Self::BootoutFailed => "bootout_failed",
        }
    }
}

/// Rollback leaves the parent update's recovery phase and timing intact.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RollbackPhase {
    Draining,
    Stopping,
    CancelAfterStop,
    Fencing,
    Disabling,
    Fenced,
    RollbackEnabling,
    Bootout,
    Restoring,
    StartingTarget,
    StartingPrevious,
    Relaunching,
}

/// Clears `active` if the command is dropped (including a panic) before `finish`.
pub(crate) struct PresentationGuard<'a> {
    view: &'a Presentation,
    done: bool,
}

impl<'a> PresentationGuard<'a> {
    pub(crate) fn new(view: &'a Presentation) -> Self {
        Self { view, done: false }
    }

    pub(crate) fn finish(&mut self, error: Option<GuiError>) {
        self.view.finish(error);
        self.done = true;
    }
}

impl Drop for PresentationGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.view.finish(Some(crate::error::GuiError::internal(
                "The update operation ended unexpectedly",
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::UpdateState;
    use serde_json::json;

    #[test]
    fn a_persisted_restart_window_expires_on_the_original_budget() {
        let view = super::Presentation::default();
        assert!(view.begin());
        view.restore_timing(super::now_ms().saturating_sub(100_000), None);
        view.progress(UpdateState::Reconciling);
        view.progress(UpdateState::StartingDaemon);
        assert!(view.expected_restart());
        view.0.lock().unwrap().timing.as_mut().unwrap().deadline = std::time::Instant::now();
        assert!(!view.expected_restart());

        view.restore_timing(super::now_ms().saturating_sub(200_000), Some(100_000));
        assert!(view.expected_restart());
        view.finish(None);
        assert!(!view.expected_restart());
    }

    /// mythos 15: Restart's countdown never pauses for the permission
    /// prompt (its budget does not); Install's still does.
    #[test]
    fn only_install_pauses_the_countdown_for_permission() {
        for bounded in [false, true] {
            let view = super::Presentation::default();
            assert!(view.begin());
            if bounded {
                view.bound_permission_wait();
            }
            view.progress(UpdateState::Stopping);
            view.progress(UpdateState::StartingDaemon);
            let wire = view.wire_progress(UpdateState::WaitingPermission);
            let timing = view.0.lock().unwrap().timing.unwrap();
            assert_eq!(timing.paused_elapsed.is_some(), !bounded);
            assert_eq!(
                wire.get("permission_pauses"),
                bounded.then_some(&json!(false))
            );
        }
    }

    /// The time a daemon spends `starting` uses up no budget, Restart's
    /// included; Restart's permission prompt does.
    #[test]
    fn a_starting_daemon_pauses_every_countdown() {
        for bounded in [false, true] {
            let view = super::Presentation::default();
            assert!(view.begin());
            if bounded {
                view.bound_permission_wait();
            }
            let paused = |phase| {
                view.progress(phase);
                assert!(view.expected_restart());
                let timing = view.0.lock().unwrap().timing.unwrap();
                timing.paused_elapsed.is_some()
            };
            assert!(!paused(UpdateState::Stopping));
            assert!(paused(UpdateState::WaitingStartup { stage: None }));
            assert_eq!(paused(UpdateState::WaitingPermission), !bounded);
            assert!(paused(UpdateState::WaitingStartup { stage: None }));
            assert!(!paused(UpdateState::WaitingDaemon {
                since: std::time::SystemTime::now()
            }));
        }
    }

    #[test]
    fn a_daemon_still_starting_after_a_late_reopen_is_expected_again() {
        let view = super::Presentation::default();
        assert!(view.begin());
        view.restore_timing(super::now_ms().saturating_sub(200_000), None);
        view.progress(UpdateState::Reconciling);
        assert!(!view.expected_restart());
        view.progress(UpdateState::WaitingStartup { stage: None });
        assert!(view.expected_restart());
        view.progress(UpdateState::WaitingDaemon {
            since: std::time::SystemTime::now(),
        });
        assert!(view.expected_restart());
    }

    #[test]
    fn a_starting_answer_names_its_stage_when_the_daemon_does() {
        let answer = |detail| {
            crate::error::GuiError::new(strata_types::Code::Busy, "git-stratad is starting", detail)
        };
        for (detail, waiting, pending) in [
            (
                json!({"reason": "starting", "startup_progress": {"label": "Scanning sessions"}}),
                json!({"phase": "waiting_startup", "stage": "Scanning sessions"}),
                json!({"phase": "startup_pending", "stage": "Scanning sessions"}),
            ),
            // Older daemons report no progress.
            (
                json!({"reason": "starting"}),
                json!({"phase": "waiting_startup"}),
                json!({"phase": "startup_pending"}),
            ),
        ] {
            let state = UpdateState::waiting_startup(&answer(detail)).unwrap();
            assert_eq!(serde_json::to_value(&state).unwrap(), waiting);
            assert_eq!(serde_json::to_value(state.pending()).unwrap(), pending);
        }
        let waiting_store = answer(json!({"reason": "store_unavailable"}));
        assert_eq!(UpdateState::waiting_startup(&waiting_store), None);
    }

    #[test]
    fn stopping_details_are_additive() {
        let state = UpdateState::Stopping;
        let wire = json!({"phase": "stopping"});
        assert_eq!(serde_json::to_value(&state).unwrap(), wire);
        assert_eq!(serde_json::from_value::<UpdateState>(wire).unwrap(), state);
        let detailed = UpdateState::StopDetail {
            slow: true,
            close_error: Some(json!("close failed")),
        };
        assert_eq!(
            serde_json::to_value(detailed).unwrap(),
            json!({
                "phase": "stop_detail", "slow": true, "close_error": "close failed"
            })
        );
    }

    #[test]
    fn old_app_end_states_match_the_wire_contract() {
        for (state, wire) in [
            (UpdateState::Cancelled, json!({"phase": "cancelled"})),
            (UpdateState::NotStarting, json!({"phase": "not_starting"})),
            (
                UpdateState::InstallFailedUnchanged,
                json!({"phase": "install_failed_unchanged"}),
            ),
            (
                UpdateState::Restored {
                    from: "0.3.0".into(),
                },
                json!({"phase": "restored", "from": "0.3.0"}),
            ),
            (
                UpdateState::RestoreFailed,
                json!({"phase": "restore_failed"}),
            ),
            (
                UpdateState::CancelBlocked,
                json!({"phase": "cancel_blocked"}),
            ),
            (
                UpdateState::BootoutFailed,
                json!({"phase": "bootout_failed"}),
            ),
            (
                UpdateState::FenceUncertain,
                json!({"phase": "fence_uncertain"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&state).unwrap(), wire);
            assert_eq!(serde_json::from_value::<UpdateState>(wire).unwrap(), state);
        }
    }

    #[test]
    fn a_cancelled_download_finishes_as_cancelled_without_an_error() {
        let view = super::Presentation::default();
        view.progress(UpdateState::Downloading {
            pct: Some(100),
            received: Some(32),
            total: Some(32),
        });
        view.finish(Some(crate::error::GuiError::new(
            strata_types::Code::InvalidInput,
            "The download was cancelled",
            serde_json::json!({"reason": "update_download_cancelled"}),
        )));
        let snapshot = view.snapshot(UpdateState::Idle, None);
        assert_eq!(snapshot["phase"], "cancelled");
        assert!(snapshot.get("operation_error").is_none());
    }

    #[test]
    fn a_dropped_download_guard_does_not_leave_downloading_active() {
        let view = super::Presentation::default();
        view.progress(UpdateState::Downloading {
            pct: Some(10),
            received: Some(1),
            total: Some(10),
        });
        {
            let _guard = super::PresentationGuard::new(&view);
        }
        let snapshot = view.snapshot(UpdateState::Idle, None);
        assert_eq!(snapshot["phase"], "install_failed_unchanged");
        assert!(snapshot.get("operation_error").is_some());
    }
}

use crate::error::GuiError;
use serde_json::json;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

pub(super) fn new_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}-{}-{}",
        std::process::id(),
        now.as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[derive(Default)]
pub(crate) struct Presentation(Mutex<View>);

#[derive(Default)]
struct View {
    id: Option<String>,
    phase: Option<UpdateState>,
    active: bool,
    error: Option<GuiError>,
    consent: Option<Value>,
    timing: Option<RestartTiming>,
    /// Restart (mythos 14b/15): the permission prompt never pauses the
    /// budget, so neither does the countdown. Install keeps the pause.
    bounded: bool,
}

#[derive(Clone, Copy)]
struct RestartTiming {
    start_ms: u64,
    deadline: std::time::Instant,
    paused_elapsed: Option<u64>,
}

impl RestartTiming {
    fn new(start_ms: u64, paused_elapsed: Option<u64>) -> Self {
        let elapsed = paused_elapsed.unwrap_or_else(|| now_ms().saturating_sub(start_ms));
        Self {
            start_ms,
            deadline: std::time::Instant::now()
                + Duration::from_millis(150_000u64.saturating_sub(elapsed)),
            paused_elapsed,
        }
    }

    fn expected(self) -> bool {
        self.paused_elapsed.map_or_else(
            || std::time::Instant::now() < self.deadline,
            |elapsed| elapsed < 150_000,
        )
    }

    fn paused(self) -> Self {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u64;
        Self {
            paused_elapsed: self
                .paused_elapsed
                .or(Some(150_000u64.saturating_sub(remaining))),
            ..self
        }
    }

    fn resumed(self) -> Self {
        self.paused_elapsed.map_or(self, |elapsed| {
            Self::new(now_ms().saturating_sub(elapsed), None)
        })
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Presentation {
    pub(crate) fn begin(&self) -> bool {
        let mut view = self.0.lock().unwrap();
        if view.active {
            return false;
        }
        *view = View {
            id: Some(new_id()),
            phase: Some(UpdateState::Confirming),
            active: true,
            ..View::default()
        };
        true
    }

    /// For an operation whose permission wait spends its budget (Restart):
    /// the countdown keeps running, and the wire says so
    /// (`permission_pauses: false`) so the WebView does not pause either.
    pub(crate) fn bound_permission_wait(&self) {
        self.0.lock().unwrap().bounded = true;
    }

    pub(crate) fn transaction_id(&self) -> Option<String> {
        self.0.lock().unwrap().id.clone()
    }

    pub(crate) fn restore_id(&self, id: &str) {
        self.0.lock().unwrap().id = Some(id.to_owned());
    }

    pub(crate) fn wire_progress(&self, phase: UpdateState) -> Value {
        self.progress(phase.clone());
        let mut value = serde_json::to_value(phase).expect("serialize update progress");
        if let Some(id) = self.transaction_id() {
            value["transaction_id"] = json!(id);
        }
        if self.0.lock().unwrap().bounded {
            value["permission_pauses"] = json!(false);
        }
        value
    }

    pub(crate) fn set_consent(&self, value: Option<Value>) {
        self.0.lock().unwrap().consent = value;
    }

    pub(crate) fn progress(&self, phase: UpdateState) {
        let mut view = self.0.lock().unwrap();
        match &phase {
            UpdateState::StopDetail { .. } => return,
            UpdateState::Stopping
            | UpdateState::Installing
            | UpdateState::Relaunching
            | UpdateState::Reconciling => {
                if view.timing.is_none() && phase == UpdateState::Stopping {
                    view.timing = Some(RestartTiming::new(now_ms(), None));
                }
            }
            UpdateState::StartingDaemon
                if !matches!(view.phase, Some(UpdateState::Reconciling))
                    || view.timing.is_none() =>
            {
                view.timing = Some(RestartTiming::new(now_ms(), None));
            }
            UpdateState::StartingDaemon => {}
            UpdateState::WaitingPermission if view.bounded => {
                view.timing = view.timing.map(RestartTiming::resumed);
            }
            UpdateState::WaitingPermission => {
                view.timing = view.timing.map(RestartTiming::paused);
            }
            // Free for every operation. A window that ran out before the app
            // was opened again starts over: the daemon is there after all.
            UpdateState::WaitingStartup { .. } => {
                view.timing = view.timing.map(|window| {
                    if window.expected() {
                        window.paused()
                    } else {
                        RestartTiming::new(window.start_ms, Some(0))
                    }
                });
            }
            UpdateState::WaitingDaemon { since } => {
                let start = since
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                view.timing = Some(
                    view.timing
                        .map_or_else(|| RestartTiming::new(start, None), RestartTiming::resumed),
                );
            }
            _ => view.timing = None,
        }
        view.phase = Some(phase);
    }

    pub(crate) fn restore_timing(&self, start_ms: u64, paused: Option<u64>) {
        self.0.lock().unwrap().timing = Some(RestartTiming::new(start_ms, paused));
    }

    pub(crate) fn finish(&self, error: Option<GuiError>) {
        let mut view = self.0.lock().unwrap();
        view.active = false;
        view.timing = None;
        view.consent = None;
        if let Some(error) = error {
            if error.reason() == Some("update_download_cancelled") {
                view.phase = Some(UpdateState::Cancelled);
                view.error = None;
                return;
            }
            if matches!(
                view.phase,
                None | Some(
                    UpdateState::Reconciling
                        | UpdateState::StartingDaemon
                        | UpdateState::WaitingDaemon { .. }
                        | UpdateState::WaitingPermission
                        | UpdateState::WaitingStartup { .. }
                )
            ) {
                view.phase = Some(UpdateState::DaemonFailed {
                    reason: error.reason().unwrap_or("update_failed").into(),
                });
            } else if matches!(
                view.phase,
                Some(UpdateState::Downloading { .. } | UpdateState::VerifyingBundle)
            ) {
                // A dropped command must not leave Downloading active; nothing
                // has been journaled yet, so the install is unchanged.
                view.phase = Some(UpdateState::InstallFailedUnchanged);
            }
            view.error = Some(error);
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.0.lock().unwrap().active
    }
    pub(crate) fn expected_restart(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .timing
            .is_some_and(RestartTiming::expected)
    }
    pub(crate) fn can_update_skill(&self) -> bool {
        let view = self.0.lock().unwrap();
        !view.active && view.phase == Some(UpdateState::Done) && view.error.is_none()
    }
    pub(crate) fn clear_completed(&self) {
        let mut view = self.0.lock().unwrap();
        if !view.active {
            *view = View::default();
        }
    }

    pub(crate) fn snapshot(&self, ready: UpdateState, pending_id: Option<&str>) -> Value {
        let view = self.0.lock().unwrap();
        let phase = view.phase.as_ref().unwrap_or(&ready);
        let mut snapshot = serde_json::to_value(phase).expect("serialize update phase");
        if let Some(id) = pending_id.or(view.id.as_deref()) {
            snapshot["transaction_id"] = json!(id);
        }
        if let Some(error) = &view.error {
            snapshot["operation_error"] = json!(error);
        }
        if let Some(consent) = &view.consent {
            snapshot["schema_consent"] = consent.clone();
        }
        if view.bounded {
            snapshot["permission_pauses"] = json!(false);
        }
        if let Some(timing) = view.timing {
            snapshot["start_requested_ms"] = json!(timing.start_ms);
            snapshot["permission_wait_elapsed_ms"] = json!(timing.paused_elapsed);
        }
        snapshot
    }
}
