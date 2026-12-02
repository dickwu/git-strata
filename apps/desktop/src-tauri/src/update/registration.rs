//! The app supervisor: while the app runs, start the daemon whenever it is
//! down, except after an explicit `git-strata daemon stop`. A changed build
//! is re-registered (bootstrapped from the current plist), never kickstarted.
//! launchd keeps login, crashes and same-build respawns. It never stops
//! anything.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::Code;

use crate::error::GuiError;
use crate::service::launchctl::{printed_failed_exit, printed_pid};
use crate::service::{
    AGENT_LABEL, AgentState, ServiceManager, agent_state, disable_and_bootout_stopped,
    enable_and_bootstrap, plist_for_home,
};

const STAMP_NAME: &str = "daemon-registration.json";
const UNLOAD_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationStamp {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdhash: Option<String>,
}

impl RegistrationStamp {
    pub fn from_bundle(version: impl Into<String>, cdhash: Option<String>) -> Self {
        Self {
            version: version.into(),
            cdhash: cdhash.map(|value| value.to_ascii_lowercase()),
        }
    }

    pub fn matches(&self, bundle: &Self) -> bool {
        self.version == bundle.version && self.cdhash == bundle.cdhash
    }
}

pub fn stamp_path(home: &Path) -> PathBuf {
    crate::update::cache::path(home).with_file_name(STAMP_NAME)
}

pub fn read_stamp(home: &Path) -> Option<RegistrationStamp> {
    let text = fs::read_to_string(stamp_path(home)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_stamp(home: &Path, stamp: &RegistrationStamp) -> Result<(), GuiError> {
    let path = stamp_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    fs::write(&path, serde_json::to_vec_pretty(stamp).map_err(io_error)?).map_err(io_error)
}

fn io_error<E: std::fmt::Display>(error: E) -> GuiError {
    GuiError::new(
        Code::Unknown,
        format!("Could not record the daemon registration: {error}"),
        json!({"reason": "daemon_registration"}),
    )
}

/// launchd's view of the job, for [`supervise`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// launchd does not have the label.
    Unloaded,
    /// Loaded with a process.
    Running,
    /// Loaded with no process; `failed` when it last ended on a signal or a
    /// non-zero exit (launchd's own respawn handles those).
    Stopped { failed: bool },
}

/// What the supervisor does about the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supervise {
    /// Up, starting, not ours to start, or left to launchd.
    Leave,
    /// The same build, loaded with no process after a clean exit: start it.
    Kickstart,
    /// A different or unrecorded build, or an unloaded job: bootstrap the
    /// current plist (a kickstart would run a changed binary under the old
    /// registration).
    Reregister,
    /// `git-strata daemon stop`: unloaded after a SIGTERM, same build. It
    /// stays stopped until Start.
    StayStopped,
}

/// The supervisor's facts. Any daemon reply, including Busy, is `up`.
#[derive(Debug, Clone, Copy)]
pub struct Observed<'a> {
    pub up: bool,
    pub has_plist: bool,
    pub disabled: bool,
    pub job: Job,
    /// `last_shutdown.json` `mode`: `stop`, `hold`, `restart` or `sigterm`.
    pub last_shutdown: Option<&'a str>,
    /// The last registration this app recorded is the bundled daemon.
    pub same_build: bool,
}

/// Decision table (fable report Rule 3; peilin: auto-start in every case
/// except an explicit CLI stop). A disabled label is a fence a flow owns
/// (its journal reconciles it), so it is left alone; a crash is launchd's.
pub fn supervise(o: &Observed) -> Supervise {
    if o.up || !o.has_plist || o.disabled {
        return Supervise::Leave;
    }
    match o.job {
        Job::Running => Supervise::Leave,
        _ if !o.same_build => Supervise::Reregister,
        Job::Unloaded if o.last_shutdown == Some("sigterm") => Supervise::StayStopped,
        Job::Unloaded => Supervise::Reregister,
        Job::Stopped { failed: true } => Supervise::Leave,
        Job::Stopped { failed: false } => Supervise::Kickstart,
    }
}

/// The daemon's `last_shutdown.json` mode, next to its socket.
pub fn last_shutdown_mode(config_dir: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    fs::File::open(config_dir.join("last_shutdown.json"))
        .ok()?
        .take(65536)
        .read_to_string(&mut text)
        .ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value["mode"].as_str().map(str::to_owned)
}

/// Drop a loaded-but-stopped job and bootstrap the current plist.
/// Kickstart would exec the new binary under the previous launch constraint.
pub fn reregister_down_daemon(service: &dyn ServiceManager, plist: &Path) -> Result<(), GuiError> {
    let state = agent_state(service, plist)?;
    match state {
        AgentState::NotInstalled | AgentState::Foreign => {
            return Err(GuiError::plist_missing(plist));
        }
        AgentState::Loaded => {
            if loaded_pid(service)?.is_some() {
                return Err(GuiError::new(
                    Code::Busy,
                    "The daemon is still running",
                    json!({"reason": "daemon_still_running"}),
                ));
            }
            disable_and_bootout_stopped(service)?;
            // Every exit after the disable must leave the label enabled:
            // recovery and Start both treat a disabled label as user intent.
            if let Err(error) = wait_unloaded(service, UNLOAD_WAIT)
                .and_then(|()| enable_and_bootstrap(service, plist))
            {
                let _ = service.enable(AGENT_LABEL);
                return Err(error);
            }
        }
        AgentState::Installed => {
            enable_and_bootstrap(service, plist)?;
        }
    }
    Ok(())
}

fn loaded_pid(service: &dyn ServiceManager) -> Result<Option<u32>, GuiError> {
    Ok(service
        .print(AGENT_LABEL)?
        .as_deref()
        .and_then(printed_pid)
        .flatten())
}

fn wait_unloaded(service: &dyn ServiceManager, budget: Duration) -> Result<(), GuiError> {
    let began = Instant::now();
    loop {
        if service.print(AGENT_LABEL)?.is_none() {
            return Ok(());
        }
        if began.elapsed() >= budget {
            return Err(GuiError::new(
                Code::Busy,
                "The launch agent did not unload after re-registration",
                json!({"reason": "bootout_still_loaded"}),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn bundled_stamp(
    home: &Path,
    daemon_version_output: &str,
    cdhash: Option<String>,
) -> Option<RegistrationStamp> {
    let version = daemon_version_output
        .trim()
        .strip_prefix("git-stratad ")
        .filter(|version| !version.is_empty())?;
    let _ = home;
    Some(RegistrationStamp::from_bundle(version, cdhash))
}

pub fn plist_exists(home: &Path) -> bool {
    plist_for_home(home).is_file()
}

/// Any reply from the daemon, including Busy or a store/TCC wait, is "up".
/// Only an explicit down or a missing socket is "down".
fn daemon_is_up(socket: &Path) -> bool {
    match strata_client::call_within(
        socket,
        "daemon_status",
        json!({"verify": false}),
        strata_client::Kind::Read,
        Duration::from_secs(2),
    ) {
        Ok(_) => true,
        Err(strata_client::CallError::Down(_)) => false,
        Err(_) => true,
    }
}

fn daemon_status(socket: &Path) -> Option<serde_json::Value> {
    strata_client::call_within(
        socket,
        "daemon_status",
        json!({"verify": false}),
        strata_client::Kind::Read,
        Duration::from_secs(2),
    )
    .ok()
}

fn job(service: &dyn ServiceManager) -> Result<Option<Job>, GuiError> {
    let Some(dump) = service.print(AGENT_LABEL)? else {
        return Ok(Some(Job::Unloaded));
    };
    Ok(match (printed_pid(&dump), printed_failed_exit(&dump)) {
        (Some(Some(_)), _) => Some(Job::Running),
        (Some(None), Some(failed)) => Some(Job::Stopped { failed }),
        // An inconclusive dump proves nothing; leave the job alone.
        _ => None,
    })
}

/// One supervisor pass: start the daemon if it is down and the table says
/// so. Returns what it decided (and did).
pub fn recover_sync(
    home: &Path,
    socket: &Path,
    service: &dyn ServiceManager,
    bundle: RegistrationStamp,
) -> Result<Supervise, GuiError> {
    let up = daemon_is_up(socket);
    if up {
        if let Some(status) = daemon_status(socket)
            && status["version"].as_str() == Some(bundle.version.as_str())
        {
            let _ = write_stamp(home, &bundle);
        }
        return Ok(Supervise::Leave);
    }
    let Some(job) = job(service)? else {
        return Ok(Supervise::Leave);
    };
    // A failed disabled-state read must not be treated as "enabled": the
    // following enable would undo a disable the user set.
    let disabled = match service.print_disabled(AGENT_LABEL) {
        Ok(disabled) => disabled,
        Err(_) => return Ok(Supervise::Leave),
    };
    let mode = socket.parent().and_then(last_shutdown_mode);
    let decision = supervise(&Observed {
        up,
        has_plist: plist_for_home(home).is_file(),
        disabled,
        job,
        last_shutdown: mode.as_deref(),
        same_build: read_stamp(home).is_some_and(|stamp| stamp.matches(&bundle)),
    });
    match decision {
        Supervise::Leave | Supervise::StayStopped => return Ok(decision),
        Supervise::Kickstart => service.kickstart(AGENT_LABEL)?,
        Supervise::Reregister => reregister_down_daemon(service, &plist_for_home(home))?,
    }
    let _ = write_stamp(home, &bundle);
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GuiError;
    use crate::service::launchctl::BootoutTarget;
    use std::sync::Mutex;

    fn bundle() -> RegistrationStamp {
        RegistrationStamp::from_bundle("0.3.6", Some("1a554a3d".into()))
    }

    fn old() -> RegistrationStamp {
        RegistrationStamp::from_bundle("0.3.5", Some("bf3cf246".into()))
    }

    fn observed(job: Job, mode: Option<&'static str>, same_build: bool) -> Observed<'static> {
        Observed {
            up: false,
            has_plist: true,
            disabled: false,
            job,
            last_shutdown: mode,
            same_build,
        }
    }

    #[test]
    fn the_supervisor_starts_a_down_daemon_except_after_a_cli_stop() {
        use Supervise::*;
        let stopped = Job::Stopped { failed: false };
        // An explicit `git-strata daemon stop`: unloaded, SIGTERM, same build.
        assert_eq!(
            supervise(&observed(Job::Unloaded, Some("sigterm"), true)),
            StayStopped
        );
        // Everything else that is down starts.
        for mode in [None, Some("stop"), Some("hold"), Some("restart")] {
            assert_eq!(
                supervise(&observed(Job::Unloaded, mode, true)),
                Reregister,
                "{mode:?}"
            );
        }
        for mode in [None, Some("stop"), Some("hold"), Some("sigterm")] {
            // A same-build app Stop or a stray signal, loaded with no process.
            assert_eq!(
                supervise(&observed(stopped, mode, true)),
                Kickstart,
                "{mode:?}"
            );
        }
        // A changed or unrecorded build is never kickstarted.
        for job in [Job::Unloaded, stopped] {
            for mode in [None, Some("sigterm")] {
                assert_eq!(
                    supervise(&observed(job, mode, false)),
                    Reregister,
                    "{job:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn the_supervisor_leaves_up_running_disabled_crashed_or_plistless_jobs() {
        let base = observed(Job::Stopped { failed: false }, Some("stop"), false);
        for o in [
            Observed { up: true, ..base },
            Observed {
                job: Job::Running,
                ..base
            },
            Observed {
                disabled: true,
                ..base
            },
            Observed {
                has_plist: false,
                ..base
            },
            Observed {
                job: Job::Stopped { failed: true },
                same_build: true,
                ..base
            },
        ] {
            assert_eq!(supervise(&o), Supervise::Leave, "{o:?}");
        }
    }

    #[test]
    fn cdhash_is_compared_case_insensitively() {
        let recorded = RegistrationStamp::from_bundle("0.3.6", Some("1A554A3D".into()));
        assert!(recorded.matches(&bundle()));
    }

    struct FakeService {
        state: Mutex<AgentState>,
        pid: Mutex<Option<u32>>,
        plist: PathBuf,
        trace: Mutex<Vec<&'static str>>,
        fail_bootout: bool,
        fail_print_after_bootout: bool,
        failed_enables: Mutex<u32>,
        last_exit: Mutex<i64>,
    }

    impl FakeService {
        fn new(state: AgentState, plist: PathBuf) -> Self {
            Self {
                state: Mutex::new(state),
                pid: Mutex::new(None),
                plist,
                trace: Mutex::new(Vec::new()),
                fail_bootout: false,
                fail_print_after_bootout: false,
                failed_enables: Mutex::new(0),
                last_exit: Mutex::new(0),
            }
        }
    }

    impl ServiceManager for FakeService {
        fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
            assert_eq!(label, AGENT_LABEL);
            if self.fail_print_after_bootout && self.trace.lock().unwrap().contains(&"bootout") {
                return Err(GuiError::new(
                    Code::Unknown,
                    "launchctl print failed",
                    json!({"reason": "launchctl_failed"}),
                ));
            }
            match *self.state.lock().unwrap() {
                AgentState::Loaded => {
                    let pid = match *self.pid.lock().unwrap() {
                        Some(pid) => format!("\n\tpid = {pid}"),
                        None => format!(
                            "\n\tstate = not running\n\tlast exit code = {}",
                            *self.last_exit.lock().unwrap()
                        ),
                    };
                    Ok(Some(format!(
                        "gui/501/{AGENT_LABEL} = {{\n\tpath = {}{pid}\n}}",
                        self.plist.display()
                    )))
                }
                _ => Ok(None),
            }
        }
        fn kickstart(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("kickstart");
            *self.pid.lock().unwrap() = Some(4242);
            Ok(())
        }
        fn print_disabled(&self, _: &str) -> Result<bool, GuiError> {
            Ok(false)
        }
        fn disable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("disable");
            Ok(())
        }
        fn bootout(&self, _: &str) -> Result<(), GuiError> {
            panic!("re-register must not call an unbound bootout")
        }
        fn bootout_targeted(&self, _: &str, target: BootoutTarget) -> Result<(), GuiError> {
            assert!(matches!(target, BootoutTarget::Stopped));
            if self.fail_bootout {
                self.trace.lock().unwrap().push("bootout");
                return Err(GuiError::new(
                    Code::Busy,
                    "the job's process changed before bootout",
                    json!({"reason": "bootout_target_changed"}),
                ));
            }
            self.trace.lock().unwrap().push("bootout");
            *self.state.lock().unwrap() = AgentState::Installed;
            Ok(())
        }
        fn enable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("enable");
            let mut failed = self.failed_enables.lock().unwrap();
            if *failed > 0 {
                *failed -= 1;
                return Err(GuiError::new(
                    Code::Unknown,
                    "launchctl enable failed",
                    json!({"reason": "launchctl_failed"}),
                ));
            }
            Ok(())
        }
        fn bootstrap(&self, plist: &Path) -> Result<(), GuiError> {
            assert_eq!(plist, self.plist);
            self.trace.lock().unwrap().push("bootstrap");
            *self.state.lock().unwrap() = AgentState::Loaded;
            Ok(())
        }
    }

    #[test]
    fn a_loaded_stale_job_is_booted_out_before_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        reregister_down_daemon(&service, &plist).unwrap();
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
    }

    #[test]
    fn a_loaded_job_with_a_pid_is_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        *service.pid.lock().unwrap() = Some(41);
        let error = reregister_down_daemon(&service, &plist).unwrap_err();
        assert_eq!(error.reason(), Some("daemon_still_running"));
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_bootout_re_enables_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Loaded, plist.clone());
        service.fail_bootout = true;
        let error = reregister_down_daemon(&service, &plist).unwrap_err();
        assert_eq!(error.reason(), Some("bootout_target_changed"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable"]
        );
    }

    #[test]
    fn a_print_failure_after_bootout_re_enables_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let mut service = FakeService::new(AgentState::Loaded, plist.clone());
        service.fail_print_after_bootout = true;
        let error = reregister_down_daemon(&service, &plist).unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable"]
        );
    }

    #[test]
    fn a_failed_enable_after_bootout_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Loaded, plist.clone());
        *service.failed_enables.lock().unwrap() = 1;
        let error = reregister_down_daemon(&service, &plist).unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "enable"]
        );
    }

    #[test]
    fn an_unloaded_job_is_bootstrapped() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService::new(AgentState::Installed, plist.clone());
        reregister_down_daemon(&service, &plist).unwrap();
        assert_eq!(*service.trace.lock().unwrap(), ["enable", "bootstrap"]);
    }

    /// A home with the plist, a socket path nobody serves (the daemon is
    /// down) and, when given, the daemon's last shutdown mode.
    fn down_home(mode: Option<&str>) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let plist = plist_for_home(&home);
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        fs::write(&plist, b"plist").unwrap();
        let config = home.join("cfg");
        fs::create_dir_all(&config).unwrap();
        if let Some(mode) = mode {
            fs::write(
                config.join("last_shutdown.json"),
                format!(r#"{{"mode":"{mode}"}}"#),
            )
            .unwrap();
        }
        (dir, home, config.join("d.sock"))
    }

    #[test]
    fn recover_kickstarts_the_same_build_and_reregisters_a_changed_one() {
        let (_d, home, socket) = down_home(Some("stop"));
        write_stamp(&home, &bundle()).unwrap();
        let service = FakeService::new(AgentState::Loaded, plist_for_home(&home));
        assert_eq!(
            recover_sync(&home, &socket, &service, bundle()).unwrap(),
            Supervise::Kickstart
        );
        assert_eq!(*service.trace.lock().unwrap(), ["kickstart"]);

        let (_d, home, socket) = down_home(Some("stop"));
        write_stamp(&home, &old()).unwrap();
        let service = FakeService::new(AgentState::Loaded, plist_for_home(&home));
        assert_eq!(
            recover_sync(&home, &socket, &service, bundle()).unwrap(),
            Supervise::Reregister
        );
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
        assert_eq!(read_stamp(&home), Some(bundle()));
    }

    #[test]
    fn recover_keeps_a_cli_stop_stopped_and_leaves_a_crash_to_launchd() {
        let (_d, home, socket) = down_home(Some("sigterm"));
        write_stamp(&home, &bundle()).unwrap();
        let service = FakeService::new(AgentState::Installed, plist_for_home(&home));
        assert_eq!(
            recover_sync(&home, &socket, &service, bundle()).unwrap(),
            Supervise::StayStopped
        );
        assert!(service.trace.lock().unwrap().is_empty());

        // Unloaded after an app flow (not a SIGTERM): bootstrap it again.
        let (_d, home, socket) = down_home(Some("hold"));
        write_stamp(&home, &bundle()).unwrap();
        let service = FakeService::new(AgentState::Installed, plist_for_home(&home));
        assert_eq!(
            recover_sync(&home, &socket, &service, bundle()).unwrap(),
            Supervise::Reregister
        );
        assert_eq!(*service.trace.lock().unwrap(), ["enable", "bootstrap"]);

        let (_d, home, socket) = down_home(None);
        write_stamp(&home, &bundle()).unwrap();
        let service = FakeService::new(AgentState::Loaded, plist_for_home(&home));
        *service.last_exit.lock().unwrap() = 1;
        assert_eq!(
            recover_sync(&home, &socket, &service, bundle()).unwrap(),
            Supervise::Leave
        );
        assert!(service.trace.lock().unwrap().is_empty());
    }

    #[test]
    fn stamp_round_trips_next_to_update_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let stamp = bundle();
        write_stamp(home, &stamp).unwrap();
        assert_eq!(read_stamp(home).as_ref(), Some(&stamp));
        assert!(stamp_path(home).ends_with("daemon-registration.json"));
    }
}
