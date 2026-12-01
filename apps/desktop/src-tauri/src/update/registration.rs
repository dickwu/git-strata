//! After an upgrade, start a down daemon so launchd registers the new binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::Code;

use crate::error::GuiError;
use crate::service::launchctl::printed_pid;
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

/// Start only when the daemon is down, a user plist exists, the label is
/// not disabled, the loaded job has no process, and the last successful
/// registration is missing or is for a different bundled daemon. A
/// same-build Stop stays stopped. Any daemon reply, including Busy, is "up".
pub fn should_start_down_daemon_after_upgrade(
    daemon_up: bool,
    has_plist: bool,
    disabled: bool,
    has_pid: bool,
    stamp: Option<&RegistrationStamp>,
    bundle: &RegistrationStamp,
) -> bool {
    has_plist
        && !disabled
        && !daemon_up
        && !has_pid
        && !stamp.is_some_and(|stamp| stamp.matches(bundle))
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

/// Bootstrap the current bundled daemon when an upgrade left it down.
/// Returns whether a re-registration was attempted.
pub fn recover_sync(
    home: &Path,
    socket: &Path,
    service: &dyn ServiceManager,
    bundle: RegistrationStamp,
) -> Result<bool, GuiError> {
    let up = daemon_is_up(socket);
    let has_pid = loaded_pid(service)?.is_some();
    // A failed disabled-state read must not be treated as "enabled": the
    // following enable would undo a disable the user set.
    let disabled = match service.print_disabled(AGENT_LABEL) {
        Ok(disabled) => disabled,
        Err(_) => return Ok(false),
    };
    let has_plist = plist_for_home(home).is_file();
    if up {
        if let Some(status) = daemon_status(socket)
            && status["version"].as_str() == Some(bundle.version.as_str())
        {
            let _ = write_stamp(home, &bundle);
        }
        return Ok(false);
    }
    if !should_start_down_daemon_after_upgrade(
        up,
        has_plist,
        disabled,
        has_pid,
        read_stamp(home).as_ref(),
        &bundle,
    ) {
        return Ok(false);
    }
    reregister_down_daemon(service, &plist_for_home(home))?;
    let _ = write_stamp(home, &bundle);
    Ok(true)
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

    #[test]
    fn a_down_daemon_after_an_upgrade_is_started() {
        assert!(should_start_down_daemon_after_upgrade(
            false,
            true,
            false,
            false,
            Some(&old()),
            &bundle()
        ));
        assert!(should_start_down_daemon_after_upgrade(
            false,
            true,
            false,
            false,
            None,
            &bundle()
        ));
    }

    #[test]
    fn a_same_build_stop_stays_stopped() {
        assert!(!should_start_down_daemon_after_upgrade(
            false,
            true,
            false,
            false,
            Some(&bundle()),
            &bundle()
        ));
    }

    #[test]
    fn a_running_or_disabled_or_unset_agent_is_left_alone() {
        assert!(!should_start_down_daemon_after_upgrade(
            true,
            true,
            false,
            false,
            Some(&old()),
            &bundle()
        ));
        assert!(!should_start_down_daemon_after_upgrade(
            false,
            true,
            true,
            false,
            Some(&old()),
            &bundle()
        ));
        assert!(!should_start_down_daemon_after_upgrade(
            false,
            false,
            false,
            false,
            Some(&old()),
            &bundle()
        ));
        assert!(!should_start_down_daemon_after_upgrade(
            false,
            true,
            false,
            true,
            Some(&old()),
            &bundle()
        ));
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
                        None => String::new(),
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
            panic!("upgrade recovery must not kickstart")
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
