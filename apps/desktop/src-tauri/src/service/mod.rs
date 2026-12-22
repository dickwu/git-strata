//! The app manages `com.gwd.git-stratad` through the login user's plist.
//! Start chooses `kickstart` or `bootstrap`; a missing plist yields
//! `plist_missing`. Move and Set up point the same plist into the bundle
//! (version-upgrade design Q3, gui.md §5.7).
//!
//! Move and update disable the label and verify the stopped job or sealed
//! daemon before unloading it (gui.md §5.9). The final probe before
//! dispatch requires the login home's plist and the same PID or stopped
//! state. A later `print` confirms unload, and an uncertain outcome keeps
//! the fence in place.
//!
//! cli.md D38 applies to Start and the fence. A loaded job needs a
//! readable plist path for fence changes. Tests use fake responses and
//! record the actual service argv.

pub(crate) mod bounded;
pub mod launchctl;
pub mod scope;
pub mod start_wait;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_types::Code;

use crate::error::GuiError;
use crate::service::start_wait::{STARTING_CAP, StartWait};
use crate::update::Clock;

/// The legacy agent's label (strata_daemon::AGENT_LABEL; the desktop may
/// not depend on strata-daemon, gui.md §2.3).
pub const AGENT_LABEL: &str = "com.gwd.git-stratad";

/// What to tell someone who would rather use a terminal.
pub const CLI_START: &str = "git-strata daemon start";

/// `~/Library/LaunchAgents/com.gwd.git-stratad.plist`
/// (strata_daemon::plist::agent_plist_path).
pub fn plist_for_home(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{AGENT_LABEL}.plist"))
}

/// Launchd operations available to the GUI.
pub trait ServiceManager: Send + Sync {
    /// launchd's dump of the job in `gui/<uid>` (`launchctl print`), or
    /// `None` when launchd does not have it.
    fn print(&self, label: &str) -> Result<Option<String>, GuiError>;
    /// Start a loaded job that is not running. Without `-k`: a running
    /// job is left alone.
    fn kickstart(&self, label: &str) -> Result<(), GuiError>;
    /// Load the job from this exact plist into `gui/<uid>`; `RunAtLoad`
    /// starts it.
    fn bootstrap(&self, plist: &Path) -> Result<(), GuiError>;

    /// Unload the label after the update coordinator has verified the shutdown or seal.
    fn bootout(&self, _label: &str) -> Result<(), GuiError> {
        Err(upgrade_unavailable())
    }
    fn bootout_targeted(
        &self,
        label: &str,
        _target: launchctl::BootoutTarget,
    ) -> Result<(), GuiError> {
        self.bootout(label)
    }
    /// [`ServiceManager::bootout_targeted`], reporting a job launchd no
    /// longer had as [`launchctl::BootoutOutcome::Absent`] instead of
    /// success (Codex l3r2 #1). The default cannot tell: it reports its own
    /// unload.
    fn bootout_targeted_outcome(
        &self,
        label: &str,
        target: launchctl::BootoutTarget,
    ) -> Result<launchctl::BootoutOutcome, GuiError> {
        self.bootout_targeted(label, target)
            .map(|()| launchctl::BootoutOutcome::Unloaded)
    }
    /// Test-only injection point named by the flow that reaches it.
    #[cfg(test)]
    fn test_point(&self, _point: &'static str) {}
    /// Inhibit launches of the label in the login user's domain.
    fn disable(&self, _label: &str) -> Result<(), GuiError> {
        Err(upgrade_unavailable())
    }
    /// Restore the enabled state of the label in the login user's domain.
    fn enable(&self, _label: &str) -> Result<(), GuiError> {
        Err(upgrade_unavailable())
    }
    /// Whether the label is disabled in the login user's domain.
    fn print_disabled(&self, _label: &str) -> Result<bool, GuiError> {
        Err(upgrade_unavailable())
    }
    /// Whether a label mutation (`disable`, `enable`, `bootout`,
    /// `bootstrap`) may still land: one of ours is still running (e.g. past
    /// its deadline), or a launchctl left by an earlier app process for this
    /// login is. A re-register record stays open while true.
    fn mutation_outstanding(&self, _label: &str) -> Result<bool, GuiError> {
        Ok(false)
    }
}

fn upgrade_unavailable() -> GuiError {
    GuiError::new(
        Code::Unsupported,
        "daemon upgrade service operations are unavailable",
        json!({ "reason": "service_operation_unavailable" }),
    )
}

/// A verified refusal before a mutating launchctl child could run.
pub(crate) fn pre_dispatch_error(error: &GuiError) -> bool {
    match error.reason() {
        Some("launchctl_failed") => {
            error.detail["step"] == "print" || error.detail["dispatched"] == false
        }
        // The launch gate refused before any launchctl child (slice 1b).
        Some("cli_stopped" | "launch_in_flight" | "launch_marker_unwritable") => true,
        Some(
            "no_home"
            | "foreign_home"
            | "foreign_agent"
            | "bootout_target_required"
            | "bootout_target_changed",
        ) => true,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// launchd has the job; Start kickstarts it.
    Loaded,
    /// The plist is there but launchd does not have the job; Start
    /// bootstraps it.
    Installed,
    /// No plist and not loaded: setup is needed, Start is not offered.
    NotInstalled,
    /// D38: HOME is not the login home, or the loaded agent comes from
    /// another plist. Start is not offered; `refusal` says which.
    Foreign,
}

/// The `legacy_agent` reply: enough for the down notice to pick its variant.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LegacyAgent {
    pub state: AgentState,
    pub label: &'static str,
    pub plist: String,
    pub command: &'static str,
    /// `foreign_home` / `foreign_agent` when `state` is `Foreign`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<GuiError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Kickstart,
    Bootstrap,
    /// Nothing dispatched: a changed build's old process was still running,
    /// so Start only waited on it (Codex r3 #5, mythos plan slice 5).
    Observed,
}

/// Live daemon startup / store scan progress forwarded from `Busy` / `starting` replies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupProgress {
    pub stage: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub indeterminate: bool,
}

/// Progress for the Start button, sent over a channel while it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum Progress {
    /// Asking launchd (`kickstart` or `bootstrap`).
    Launching {
        action: Action,
    },
    /// launchd took it; the socket does not answer yet.
    Waiting,
    /// The daemon answers `Busy` while it waits for its store (waiting.rs).
    /// `tcc` when the error looks like macOS still deciding on the
    /// removable volume (EPERM / EACCES / EINTR).
    WaitingStore {
        tcc: bool,
    },
    /// The daemon is starting and scanning its store or recovering sessions.
    Recovering {
        #[serde(skip_serializing_if = "Option::is_none")]
        startup_progress: Option<StartupProgress>,
    },
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Started {
    pub action: Action,
    pub waited_ms: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct WaitPolicy {
    pub interval: Duration,
    /// Time without a `starting` answer: no answer, or no store.
    pub timeout: Duration,
    /// The whole wait, time spent `starting` included.
    pub cap: Duration,
}

impl WaitPolicy {
    /// The daemon binds its socket before it opens the store, so a healthy
    /// start answers within a second or two; 30 s covers a slow login.
    pub const PRODUCTION: WaitPolicy = WaitPolicy {
        interval: Duration::from_millis(500),
        timeout: Duration::from_secs(30),
        cap: STARTING_CAP,
    };

    fn wait(&self) -> StartWait {
        StartWait::new(Instant::now(), self.timeout, self.cap)
    }

    /// Count a reading of the daemon. An error once no further interval
    /// fits; `last` words a timeout.
    fn charge(&self, wait: &mut StartWait, seen: &Seen, last: &Seen) -> Result<(), GuiError> {
        wait.read(Instant::now(), matches!(seen, Seen::Recovering { .. }));
        if wait.left() >= self.interval {
            Ok(())
        } else if wait.capped() {
            Err(GuiError::still_starting())
        } else {
            Err(GuiError::start_waited(last, self.timeout.as_secs()))
        }
    }
}

/// errno values the daemon's store wait reports while TCC has not decided
/// (waiting.rs: EINTR while the prompt is up, EPERM / EACCES before consent).
const TCC_ERRNOS: [i64; 3] = [1, 4, 13];

/// How one `daemon_status` probe reads during a start.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
    Ready,
    Down,
    Store {
        tcc: bool,
        message: String,
    },
    Recovering {
        startup_progress: Option<StartupProgress>,
    },
}

fn classify(res: &Result<Value, GuiError>) -> Seen {
    let e = match res {
        Ok(_) => return Seen::Ready,
        Err(e) => e,
    };
    match e.reason() {
        Some("store_unavailable") => {
            let last = e.detail.get("last_error");
            let errno = last
                .and_then(|l| l.get("detail"))
                .and_then(|d| d.get("errno"))
                .and_then(Value::as_i64);
            let message = last
                .and_then(|l| l.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(&e.message)
                .to_string();
            Seen::Store {
                tcc: errno.is_some_and(|n| TCC_ERRNOS.contains(&n)),
                message,
            }
        }
        Some("starting") => {
            let startup_progress = e
                .detail
                .get("startup_progress")
                .and_then(|v| serde_json::from_value::<StartupProgress>(v.clone()).ok());
            Seen::Recovering { startup_progress }
        }
        // daemon_down, daemon_timeout and anything else: keep waiting.
        _ => Seen::Down,
    }
}

impl GuiError {
    pub fn plist_missing(plist: &Path) -> GuiError {
        GuiError::new(
            Code::InvalidInput,
            format!("no launch agent at {}", plist.display()),
            json!({ "reason": "plist_missing", "plist": plist.to_string_lossy(), "label": AGENT_LABEL }),
        )
    }

    pub fn launchctl_failed(step: &str, status: Option<i32>, stderr: &str) -> GuiError {
        let text = stderr.trim();
        GuiError::new(
            Code::Unknown,
            if text.is_empty() {
                format!("launchctl {step} failed")
            } else {
                format!("launchctl {step} failed: {text}")
            },
            json!({ "reason": "launchctl_failed", "step": step, "status": status, "stderr": text }),
        )
    }

    fn start_waited(seen: &Seen, secs: u64) -> GuiError {
        match seen {
            Seen::Store { tcc: true, message } => GuiError::new(
                Code::Busy,
                format!("the daemon is waiting for macOS to allow access to its volume: {message}"),
                json!({ "reason": "tcc_pending", "seconds": secs, "store_error": message }),
            ),
            Seen::Store {
                tcc: false,
                message,
            } => GuiError::new(
                Code::Busy,
                format!("the daemon started but cannot open its store: {message}"),
                json!({ "reason": "store_unavailable", "seconds": secs, "store_error": message }),
            ),
            _ => GuiError::new(
                Code::Busy,
                format!("launchd took the start, but the daemon did not answer within {secs} s"),
                json!({ "reason": "start_timeout", "seconds": secs }),
            ),
        }
    }

    /// Not a failure: the daemon answers, and it goes on starting.
    pub(crate) fn still_starting() -> GuiError {
        GuiError::new(
            Code::Busy,
            "the daemon is still starting",
            json!({ "reason": "still_starting" }),
        )
    }

    pub fn start_in_flight() -> GuiError {
        GuiError::new(
            Code::Busy,
            "a start is already in progress",
            json!({ "reason": "start_in_flight" }),
        )
    }

    pub fn not_main_window(label: &str) -> GuiError {
        GuiError::new(
            Code::InvalidInput,
            format!("only the main window may start the daemon (called from `{label}`)"),
            json!({ "reason": "not_main_window", "window": label }),
        )
    }
}

/// Commands that run launchctl answer only the main window (the
/// capability already scopes them to it; this is the second lock).
pub fn main_only(label: &str) -> Result<(), GuiError> {
    if label == "main" {
        Ok(())
    } else {
        Err(GuiError::not_main_window(label))
    }
}

/// `plist` is this (login) home's plist; a loaded agent from any other
/// plist is `foreign_agent` (D38).
pub fn agent_state(sm: &dyn ServiceManager, plist: &Path) -> Result<AgentState, GuiError> {
    if let Some(dump) = sm.print(AGENT_LABEL)? {
        scope::owned(&dump, plist)?;
        Ok(AgentState::Loaded)
    } else if plist.is_file() {
        Ok(AgentState::Installed)
    } else {
        Ok(AgentState::NotInstalled)
    }
}

/// `kickstart` when loaded, `bootstrap` of the plist when installed,
/// `plist_missing` otherwise.
pub fn choose(state: AgentState, plist: &Path) -> Result<Action, GuiError> {
    match state {
        AgentState::Loaded => Ok(Action::Kickstart),
        AgentState::Installed => Ok(Action::Bootstrap),
        AgentState::NotInstalled => Err(GuiError::plist_missing(plist)),
        // agent_state returns the refusal itself; never a state to act on.
        AgentState::Foreign => Err(GuiError::internal("refusing a foreign launch agent")),
    }
}

/// The one launchctl verb a start runs after `print`.
pub fn run(sm: &dyn ServiceManager, action: Action, plist: &Path) -> Result<(), GuiError> {
    match action {
        Action::Kickstart => sm.kickstart(AGENT_LABEL),
        Action::Bootstrap => sm.bootstrap(plist),
        Action::Observed => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootoutOutcome {
    Unloaded,
    DefiniteFailure,
    Uncertain,
}

/// Poll the owned job after the bootout call returns. Measure the exit timeout
/// from this point so preflight, spawning or waiting for the child cannot
/// shorten it. Pass `None` for an unknown child result, as during recovery.
/// Handle target and scope refusals before polling because they precede dispatch.
/// `DefiniteFailure` requires two post-timeout probes of `expected_plist`
/// with the same pid or no pid. It permits unwinding the fence while loaded.
pub async fn wait_for_bootout<F, Fut>(
    mut print: F,
    expected_plist: &Path,
    clock: &dyn Clock,
    exit_timeout: Duration,
    child: Option<&Result<(), GuiError>>,
) -> BootoutOutcome
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<String>, GuiError>>,
{
    const POLL: Duration = Duration::from_secs(5);
    let Some(deadline) = clock.monotonic().checked_add(exit_timeout) else {
        return BootoutOutcome::Uncertain;
    };
    let nonzero_exit = child.and_then(|r| r.as_ref().err()).is_some_and(|error| {
        error.reason() == Some("launchctl_failed")
            && error.detail["step"] == launchctl::Verb::Bootout.as_str()
            && error.detail["status"]
                .as_i64()
                .is_some_and(|status| status > 0)
    });
    loop {
        let after_exit_timeout = clock.monotonic() >= deadline;
        let probe = print().await;
        if matches!(probe, Ok(None)) {
            return BootoutOutcome::Unloaded;
        }
        if after_exit_timeout {
            if nonzero_exit
                && let Ok(Some(dump)) = probe
                && let Some(pid) = launchctl::printed_owned_pid(&dump, expected_plist)
            {
                clock.sleep(POLL).await;
                match print().await {
                    Ok(None) => return BootoutOutcome::Unloaded,
                    Ok(Some(dump))
                        if launchctl::printed_owned_pid(&dump, expected_plist) == Some(pid) =>
                    {
                        return BootoutOutcome::DefiniteFailure;
                    }
                    _ => {}
                }
            }
            return BootoutOutcome::Uncertain;
        }
        let delay = deadline
            .saturating_duration_since(clock.monotonic())
            .min(POLL);
        if !delay.is_zero() {
            clock.sleep(delay).await;
        }
    }
}

/// Probe until the daemon answers or `policy` runs out. Progress is sent only
/// when it changes.
pub async fn wait_ready<F, Fut>(
    mut probe: F,
    policy: WaitPolicy,
    progress: &mut (dyn FnMut(Progress) + Send),
) -> Result<Duration, GuiError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Value, GuiError>>,
{
    let started = Instant::now();
    let mut wait = policy.wait();
    let mut last = Seen::Down;
    let mut sent: Option<Progress> = None;
    let mut send = |p: Progress, progress: &mut (dyn FnMut(Progress) + Send)| {
        if sent.as_ref() != Some(&p) {
            sent = Some(p.clone());
            progress(p);
        }
    };
    send(Progress::Waiting, progress);
    loop {
        let seen = classify(&probe().await);
        match &seen {
            Seen::Ready => {
                send(Progress::Ready, progress);
                return Ok(started.elapsed());
            }
            Seen::Down => {}
            Seen::Store { tcc, .. } => send(Progress::WaitingStore { tcc: *tcc }, progress),
            Seen::Recovering { startup_progress } => send(
                Progress::Recovering {
                    startup_progress: startup_progress.clone(),
                },
                progress,
            ),
        }
        // A daemon that has answered once and then drops (a respawn) keeps
        // the more telling earlier reading.
        if seen != Seen::Down {
            last = seen.clone();
        }
        policy.charge(&mut wait, &seen, &last)?;
        tokio::time::sleep(policy.interval).await;
    }
}

/// The managed state behind `legacy_agent` / `daemon_start`.
pub struct Starter {
    home: Option<PathBuf>,
    /// The login home (D38); `None` when it cannot be resolved, which
    /// refuses every start.
    login: Option<PathBuf>,
    sm: Arc<dyn ServiceManager>,
    policy: WaitPolicy,
    busy: AtomicBool,
    lifecycle: Option<Arc<tokio::sync::Mutex<()>>>,
    /// Whether the bundled daemon differs from the last recorded
    /// registration (bounded probes; `true` when unknown, and when there
    /// is no check at all).
    build_changed: Option<BuildCheck>,
}

pub type BuildCheck = Arc<dyn Fn() -> bool + Send + Sync>;

struct Slot<'a>(&'a AtomicBool);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Starter {
    pub fn new(
        home: Option<PathBuf>,
        login: Option<PathBuf>,
        sm: Arc<dyn ServiceManager>,
        policy: WaitPolicy,
    ) -> Starter {
        Starter {
            home,
            login,
            sm,
            policy,
            busy: AtomicBool::new(false),
            lifecycle: None,
            build_changed: None,
        }
    }

    /// HOME from the environment (the socket uses the same), the login
    /// home from the password database, the real launchctl, the
    /// production wait.
    pub fn from_env() -> Starter {
        Starter::new(
            scope::env_home(),
            scope::login_home(),
            Arc::new(launchctl::Launchctl::new()),
            WaitPolicy::PRODUCTION,
        )
    }

    pub(crate) fn with_lifecycle(mut self, lifecycle: Arc<tokio::sync::Mutex<()>>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }

    pub(crate) fn with_build_check(mut self, check: BuildCheck) -> Self {
        self.build_changed = Some(check);
        self
    }

    fn home(&self) -> Result<&Path, GuiError> {
        self.home.as_deref().ok_or_else(GuiError::no_home)
    }

    /// D38: the plist of the canonical login home, or `foreign_home`
    /// before any launchctl.
    fn plist(&self) -> Result<PathBuf, GuiError> {
        let home = scope::lifecycle_scope(self.home()?, self.login.as_deref())?;
        Ok(plist_for_home(&home))
    }

    pub async fn agent(&self) -> Result<LegacyAgent, GuiError> {
        let home = self.home()?;
        let foreign = |plist: &Path, e: GuiError| LegacyAgent {
            state: AgentState::Foreign,
            label: AGENT_LABEL,
            plist: plist.to_string_lossy().into_owned(),
            command: CLI_START,
            refusal: Some(e),
        };
        let plist = match self.plist() {
            Ok(p) => p,
            Err(e) if e.reason() == Some("foreign_home") => {
                return Ok(foreign(&plist_for_home(home), e));
            }
            Err(e) => return Err(e),
        };
        let sm = self.sm.clone();
        let p = plist.clone();
        let state = match tokio::task::spawn_blocking(move || agent_state(sm.as_ref(), &p))
            .await
            .map_err(|e| GuiError::internal(format!("agent check panicked: {e}")))?
        {
            Ok(s) => s,
            Err(e) if e.reason() == Some("foreign_agent") => return Ok(foreign(&plist, e)),
            Err(e) => return Err(e),
        };
        Ok(LegacyAgent {
            state,
            label: AGENT_LABEL,
            plist: plist.to_string_lossy().into_owned(),
            command: CLI_START,
            refusal: None,
        })
    }

    /// One start at a time; launchctl on a blocking thread, then the wait.
    pub async fn start<F, Fut>(
        &self,
        probe: F,
        progress: &mut (dyn FnMut(Progress) + Send),
    ) -> Result<Started, GuiError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Value, GuiError>>,
    {
        let plist = self.plist()?;
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(GuiError::start_in_flight());
        }
        let _slot = Slot(&self.busy);
        let mut journal = None;
        let mut stamp_home = None;
        let mut config_dir = None;
        let mut launch_gate = None;
        let mut shutdown_baseline = None;
        let _lifecycle = if let Some(lifecycle) = &self.lifecycle {
            let guard = lifecycle
                .try_lock()
                .map_err(|_| GuiError::start_in_flight())?;
            let home = scope::lifecycle_scope(self.home()?, self.login.as_deref())?;
            let dir = crate::update::registration::config_dir_for_home(&home);
            // Codex l2r3 #1: the click's view of a recorded CLI stop, before
            // the journal reconciliation (which can wait); only this
            // observation is lifted below.
            // Codex l3r1 #3: with it, the shutdown record seen now; a job
            // this Start sees loaded and then finds booted out keeps that
            // stop as evidence with this baseline.
            let (stop_at_click, baseline) = {
                let dir = dir.clone();
                tokio::task::spawn_blocking(move || {
                    crate::update::registration::read_stop_intent(&dir).map(|intent| {
                        (
                            intent,
                            crate::update::registration::last_shutdown_identity(&dir),
                        )
                    })
                })
                .await
                .map_err(|e| GuiError::internal(format!("intent read panicked: {e}")))??
            };
            shutdown_baseline = baseline;
            let document = crate::update::cache::path(&home);
            let store = crate::update::txn::TxnStore::new(document.clone());
            {
                let sm = self.sm.clone();
                tokio::task::spawn_blocking(move || {
                    let store = crate::update::txn::TxnStore::new(document);
                    crate::update::reregister_journal::reconcile(&store, sm.as_ref())
                })
                .await
                .map_err(|e| GuiError::internal(format!("reconcile panicked: {e}")))??;
            }
            store.require_idle()?;
            // The user asked to start: the CLI stop recorded when they
            // clicked no longer holds, nor does earlier unload evidence; a
            // stop recorded since does (Codex l2r3 #1). The launch gate
            // stays held until this Start dispatched, so a CLI stop issued
            // meanwhile runs after it (Codex r3 #1).
            let gate = tokio::task::spawn_blocking({
                let dir = dir.clone();
                move || {
                    crate::update::registration::supersede_stop_intent(
                        &dir,
                        stop_at_click.as_deref(),
                    )
                }
            })
            .await
            .map_err(|e| GuiError::internal(format!("launch gate panicked: {e}")))??;
            launch_gate = Some(gate);
            crate::update::reregister_journal::forget_unload(&store)?;
            journal = Some(store);
            config_dir = Some(dir);
            stamp_home = Some(home);
            Some(guard)
        } else {
            None
        };
        let sm = self.sm.clone();
        let state = {
            let sm = sm.clone();
            let p = plist.clone();
            tokio::task::spawn_blocking(move || agent_state(sm.as_ref(), &p))
                .await
                .map_err(|e| GuiError::internal(format!("agent check panicked: {e}")))??
        };
        let mut action = choose(state, &plist)?;
        // Codex l2r2 #5: the build check runs here, under the lifecycle
        // lock and the launch gate, right before dispatch: a same-version
        // daemon replaced while Start waited for either is seen. Codex l2r1
        // #5: no check means no build identity (a release app opened
        // outside /Applications): unconfirmed counts as changed, so a
        // stopped job is re-registered rather than kickstarted.
        let changed = match self.build_changed.clone() {
            Some(check) if action == Action::Kickstart => {
                tokio::task::spawn_blocking(move || check())
                    .await
                    .unwrap_or(true)
            }
            Some(_) => false,
            None => true,
        };
        // The program the plist names now: the bootstrap below must still
        // find it there (a plist replaced meanwhile is never loaded). Codex
        // l2r3 #4: kept as the identity even when the executable is missing
        // now (the check at dispatch then refuses unless it is there and the
        // plist still names it); a plist with no readable program is never
        // bootstrapped.
        let program = {
            let p = plist.clone();
            tokio::task::spawn_blocking(move || crate::update::registration::plist_program(&p))
                .await
                .ok()
                .flatten()
        };
        // A changed build is never kickstarted: re-register it (journaled)
        // when the loaded job has no process.
        let reregister = action == Action::Kickstart && changed && journal.is_some();
        if reregister {
            action = Action::Bootstrap;
            // The registration is about to change: the previous positive
            // stamp no longer describes it. The supervisor records the new
            // one once the daemon proves it serves the bundled build.
            if let Some(home) = &stamp_home {
                crate::update::registration::forget_stamp(home);
            }
        }
        if action == Action::Bootstrap && program.is_none() && cfg!(target_os = "macos") {
            return Err(crate::update::registration::program_unreadable(&plist));
        }
        progress(Progress::Launching { action });
        let p = plist.clone();
        // Start holds the gate itself (taken above): its re-register
        // dispatches under that gate instead of taking it again.
        let dir = config_dir.unwrap_or_default();
        let update_json = stamp_home.as_deref().map(crate::update::cache::path);
        // Codex l2r3 #4: a kickstart's final build check runs inside the
        // gated dispatch, after the earlier label change settled; a build
        // replaced during that wait is re-registered instead.
        let late_check = self
            .build_changed
            .clone()
            .filter(|_| action == Action::Kickstart);
        let (observing, launched) = {
            let (sm, dir, program) = (sm.clone(), dir.clone(), program.clone());
            let baseline = shutdown_baseline.clone();
            tokio::task::spawn_blocking(move || {
                let held = launch_gate;
                // Start's own launch settles under the gate too (slice 1b).
                let go =
                    |action: Action, held: Option<&crate::update::registration::LaunchGate>| {
                        // Codex l2r2 #5: right before a bootstrap reads it, the
                        // plist must still name the program it named above.
                        let checked = || {
                            if action == Action::Bootstrap
                                && let Some(program) = &program
                            {
                                crate::update::registration::check_plist_program(&p, program)?;
                            }
                            if action == Action::Kickstart
                                && let Some(check) = &late_check
                                && check()
                            {
                                return Err(build_changed_at_dispatch());
                            }
                            if action == Action::Bootstrap
                                && let Some(update_json) = &update_json
                            {
                                crate::update::registration::drop_stamp_before(
                                    update_json,
                                    crate::update::registration::RegistrationChange::StartBootstrap,
                                );
                            }
                            run(sm.as_ref(), action, &p)
                        };
                        match held {
                            Some(gate) => crate::update::registration::launch_under(
                                gate,
                                sm.as_ref(),
                                checked,
                            ),
                            None => checked(),
                        }
                    };
                let rereg =
                    |store: crate::update::txn::TxnStore,
                     held: Option<crate::update::registration::LaunchGate>| {
                        if program.is_none() && cfg!(target_os = "macos") {
                            return Err(crate::update::registration::program_unreadable(&p));
                        }
                        match crate::update::registration::reregister_down_daemon_gated(
                            sm.as_ref(),
                            &p,
                            &store,
                            &dir,
                            held.as_ref(),
                            program.as_deref(),
                            &crate::update::registration::IfUnloaded::Hold {
                                baseline: baseline.clone(),
                            },
                        ) {
                            // A changed build is never kickstarted (Codex r3
                            // #5): the old process may exit at any moment and
                            // a kickstart would then launch the new binary on
                            // the old registration. Send nothing; watch it. The
                            // gate is let go while watching (a CLI stop may run;
                            // the later re-register takes the gate and honours
                            // its intent).
                            Err(e) if e.reason() == Some("daemon_still_running") => {
                                drop(held);
                                Ok((Some(store), Action::Bootstrap))
                            }
                            other => other.map(|()| (None, Action::Bootstrap)),
                        }
                    };
                match journal {
                    Some(store) if reregister => rereg(store, held),
                    // Codex l2r3 #3: an unloaded job is bootstrapped with
                    // launch evidence, like the supervisor's first bootstrap.
                    Some(store) if action == Action::Bootstrap => {
                        crate::update::registration::bootstrap_journaled(
                            sm.as_ref(),
                            &p,
                            program.as_deref(),
                            &store,
                            &dir,
                            held.as_ref(),
                            crate::update::registration::RegistrationChange::StartBootstrap,
                        )
                        .map(|()| (None, action))
                    }
                    Some(store) => match go(action, held.as_ref()) {
                        Err(e) if e.reason() == Some("build_changed_at_dispatch") => {
                            rereg(store, held)
                        }
                        other => other.map(|()| (None, action)),
                    },
                    None => go(action, held.as_ref()).map(|()| (None, action)),
                }
            })
            .await
            .map_err(|e| GuiError::internal(format!("launchctl call panicked: {e}")))??
        };
        action = launched;
        let mut policy = self.policy;
        let mut probe = probe;
        if let Some(store) = observing {
            action = Action::Observed;
            let watched = Watched {
                plist: plist.clone(),
                program,
                dir,
                baseline: shutdown_baseline,
            };
            let begun = Instant::now();
            observe_running(&mut probe, policy, sm, watched, store).await?;
            // Start holds the lifecycle lock for both waits: one cap.
            policy.cap = policy.cap.saturating_sub(begun.elapsed());
        }
        let waited = wait_ready(probe, policy, progress).await?;
        Ok(Started {
            action,
            waited_ms: waited.as_millis() as u64,
        })
    }
}

/// The registration Start watches: its plist, the program that plist named,
/// the config dir, and the shutdown record seen at the click (Codex l3r1
/// #3: kept as the baseline of a bootout seen while watching).
struct Watched {
    plist: PathBuf,
    program: Option<PathBuf>,
    dir: PathBuf,
    baseline: Option<String>,
}

/// Start found a changed build's old process still running and sent
/// nothing. Wait for it within the start budget: if it serves, Start is
/// done; once `print` shows it gone, re-register (journaled, through the
/// launch gate) exactly once, then [`wait_ready`] as usual. Nothing is ever
/// kickstarted here.
async fn observe_running<F, Fut>(
    probe: &mut F,
    policy: WaitPolicy,
    sm: Arc<dyn ServiceManager>,
    watched: Watched,
    store: crate::update::txn::TxnStore,
) -> Result<(), GuiError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Value, GuiError>>,
{
    let mut wait = policy.wait();
    let mut store = Some(store);
    loop {
        let seen = classify(&probe().await);
        if seen == Seen::Ready {
            return Ok(());
        }
        let journal = store.take().expect("observing journal");
        let (sm2, p, d, program) = (
            sm.clone(),
            watched.plist.clone(),
            watched.dir.clone(),
            watched.program.clone(),
        );
        let if_unloaded = crate::update::registration::IfUnloaded::Hold {
            baseline: watched.baseline.clone(),
        };
        let (result, journal) = tokio::task::spawn_blocking(move || {
            // Takes the gate itself: a CLI stop since this Start holds.
            let result = crate::update::registration::reregister_down_daemon_gated(
                sm2.as_ref(),
                &p,
                &journal,
                &d,
                None,
                program.as_deref(),
                &if_unloaded,
            );
            (result, journal)
        })
        .await
        .map_err(|e| GuiError::internal(format!("launchctl call panicked: {e}")))?;
        match result {
            // Re-registered once; the caller waits for it to serve.
            Ok(()) => return Ok(()),
            Err(e) if e.reason() == Some("daemon_still_running") => {}
            Err(e) => return Err(e),
        }
        store = Some(journal);
        policy.charge(&mut wait, &seen, &Seen::Down)?;
        tokio::time::sleep(policy.interval).await;
    }
}

/// Disable the label and unload a verified-stopped job. Re-enable on
/// bootout failure so a later Start or login can still load it.
pub fn disable_and_bootout_stopped(service: &dyn ServiceManager) -> Result<(), GuiError> {
    disable_and_bootout_stopped_outcome(service).map(|_| ())
}

/// [`disable_and_bootout_stopped`], telling a job that was already gone
/// apart from the app's own unload (Codex l3r2 #1). An absent job leaves
/// the label disabled, like a successful bootout: the caller's unwind
/// enables it.
pub fn disable_and_bootout_stopped_outcome(
    service: &dyn ServiceManager,
) -> Result<launchctl::BootoutOutcome, GuiError> {
    service.disable(AGENT_LABEL)?;
    match service.bootout_targeted_outcome(AGENT_LABEL, launchctl::BootoutTarget::Stopped) {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            let _ = service.enable(AGENT_LABEL);
            Err(error)
        }
    }
}

/// Codex l3r2 #1: disable and unload the stopped job the caller read loaded
/// from the app's plist. A job already gone at the app's bootout, or gone
/// after a failed one, was unloaded by someone else (a 0.3.4-0.3.6 CLI
/// stop), not by the app:
/// [`unloaded_elsewhere`](crate::update::registration::unloaded_elsewhere),
/// so nothing is bootstrapped.
///
/// Codex l3r3 #2: a job gone after the app's own bootout call failed past
/// dispatch (`dispatched: true`: its child timed out or failed, and the
/// unload may have landed) is the app's unload, not a stop: the caller
/// re-registers it as intended.
pub fn disable_and_bootout_seen_loaded(service: &dyn ServiceManager) -> Result<(), GuiError> {
    let outcome = disable_and_bootout_stopped_outcome(service).or_else(|error| {
        match service.print(AGENT_LABEL) {
            Ok(None) if error.detail["dispatched"] == json!(true) => {
                Ok(launchctl::BootoutOutcome::Unloaded)
            }
            Ok(None) => Ok(launchctl::BootoutOutcome::Absent),
            _ => Err(error),
        }
    })?;
    match outcome {
        launchctl::BootoutOutcome::Absent => Err(crate::update::registration::unloaded_elsewhere()),
        launchctl::BootoutOutcome::Unloaded => Ok(()),
    }
}

/// Restore the enabled state and load the job from this plist.
pub fn enable_and_bootstrap(service: &dyn ServiceManager, plist: &Path) -> Result<(), GuiError> {
    service.enable(AGENT_LABEL)?;
    service.bootstrap(plist)
}

/// Codex l2r1 #5: a gated launch's `enable` then [`bootstrap_checked`]: the
/// plist's program is read after `enable`, right before `bootstrap`.
pub fn enable_and_bootstrap_checked(
    service: &dyn ServiceManager,
    plist: &Path,
    program: Option<&Path>,
) -> Result<(), GuiError> {
    service.enable(AGENT_LABEL)?;
    bootstrap_checked(service, plist, program)
}

/// Codex l2r1 #5: inside the gated dispatch, check that the plist still
/// names `program` (the app's bundled daemon) immediately before
/// `bootstrap` reads it: a plist replaced while the flow waited for the
/// launch gate is never bootstrapped. `None`: the caller has no bundled
/// program to check (Start).
pub fn bootstrap_checked(
    service: &dyn ServiceManager,
    plist: &Path,
    program: Option<&Path>,
) -> Result<(), GuiError> {
    if let Some(program) = program {
        crate::update::registration::check_plist_program(plist, program)?;
    }
    service.bootstrap(plist)
}

/// Codex l2r3 #4: a kickstart's final build check, inside the gated
/// dispatch, found the bundled build replaced: nothing was sent; Start
/// re-registers it instead.
fn build_changed_at_dispatch() -> GuiError {
    GuiError::new(
        Code::Busy,
        "The bundled daemon changed while Start waited",
        json!({"reason": "build_changed_at_dispatch", "dispatched": false}),
    )
}

/// What a launch that returned an error left behind (Codex l2r2 #4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// Nothing was dispatched, or its child exited with a failure status
    /// and launchd has no job.
    NotLanded,
    /// launchd has the job: the launch loaded it.
    Landed,
    /// A child past its deadline may still land it (or already landed it
    /// and someone else unloaded it since), or a read failed.
    Uncertain,
}

/// Codex l2r3 #2: the launchctl child exited with a failure status before
/// its deadline. Only that (or a refusal before any child ran) is known not
/// to have registered the job; a child that outlived its deadline (its
/// error carries the child's `pid`), an unreadable reply or an error from
/// elsewhere may have landed it, even when launchd shows no job now (a
/// frozen CLI can boot a late landing out before the error is classified).
fn exited_with_failure(error: &GuiError) -> bool {
    error.reason() == Some("launchctl_failed")
        && error.detail["status"].is_i64()
        && error.detail.get("pid").is_none()
}

/// After a launch returned `error`: see [`Landing`]. `dispatched`: the
/// launchctl call was made.
pub fn landing_after_error(
    service: &dyn ServiceManager,
    dispatched: bool,
    error: &GuiError,
) -> Landing {
    if !dispatched || error.detail["dispatched"] == serde_json::json!(false) {
        return Landing::NotLanded;
    }
    match service.print(AGENT_LABEL) {
        Ok(Some(_)) => Landing::Landed,
        Ok(None)
            if exited_with_failure(error)
                && matches!(service.mutation_outstanding(AGENT_LABEL), Ok(false)) =>
        {
            // Read again after the child check: a child that landed just
            // before it exited shows up here.
            match service.print(AGENT_LABEL) {
                Ok(None) => Landing::NotLanded,
                Ok(Some(_)) => Landing::Landed,
                Err(_) => Landing::Uncertain,
            }
        }
        _ => Landing::Uncertain,
    }
}

/// [`bootstrap_checked`], with the journal's launch evidence written right
/// before the launchctl call (Codex l2r2 #4): an app that dies at any
/// point after it leaves an uncertain launch, never none. A failed write
/// dispatches nothing. `dispatched` tells the caller's failure path
/// whether the call was made.
///
/// Codex l3r1 #2: the evidence write takes a blocking lock and syncs, so
/// the plist's program and the recorded CLI stop are checked again after
/// it, immediately before the service call. A failed final check is
/// undispatched (`dispatched` stays false).
pub fn journaled_bootstrap(
    service: &dyn ServiceManager,
    plist: &Path,
    program: Option<&Path>,
    config_dir: &Path,
    journal: &crate::update::txn::TxnStore,
    dispatched: &std::cell::Cell<bool>,
) -> Result<(), GuiError> {
    let check = || {
        if let Some(program) = program {
            crate::update::registration::check_plist_program(plist, program)?;
        }
        crate::update::registration::recheck_stop(config_dir)
    };
    check()?;
    #[cfg(test)]
    tests::after_first_check();
    crate::update::reregister_journal::mark_dispatched(journal)?;
    check()?;
    dispatched.set(true);
    service.bootstrap(plist)
}

/// Re-register a stopped job: disable, targeted bootout, enable, bootstrap.
/// Re-enables the label if any step after disable fails.
pub fn reregister_stopped_job(service: &dyn ServiceManager, plist: &Path) -> Result<(), GuiError> {
    disable_and_bootout_stopped(service)?;
    match enable_and_bootstrap(service, plist) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = service.enable(AGENT_LABEL);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests;
