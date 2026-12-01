//! After an upgrade, start a down daemon so launchd registers the new binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::Code;

use crate::error::GuiError;
use crate::service::{AGENT_LABEL, AgentState, ServiceManager, agent_state, plist_for_home};

const STAMP_NAME: &str = "daemon-registration.json";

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
/// not disabled, and the last successful registration is missing or is for
/// a different bundled daemon. A same-build Stop stays stopped.
pub fn should_start_down_daemon_after_upgrade(
    daemon_serving: bool,
    has_plist: bool,
    disabled: bool,
    stamp: Option<&RegistrationStamp>,
    bundle: &RegistrationStamp,
) -> bool {
    has_plist && !disabled && !daemon_serving && !stamp.is_some_and(|stamp| stamp.matches(bundle))
}

/// Drop the possibly stale job and bootstrap the current plist. Kickstart
/// would exec the new binary under the previous launch constraint.
pub fn reregister_down_daemon(service: &dyn ServiceManager, plist: &Path) -> Result<(), GuiError> {
    let state = agent_state(service, plist)?;
    match state {
        AgentState::NotInstalled | AgentState::Foreign => {
            return Err(GuiError::plist_missing(plist));
        }
        AgentState::Loaded => {
            service.disable(AGENT_LABEL)?;
            service.bootout(AGENT_LABEL)?;
            service.enable(AGENT_LABEL)?;
        }
        AgentState::Installed => {
            service.enable(AGENT_LABEL)?;
        }
    }
    service.bootstrap(plist)?;
    Ok(())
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

fn daemon_is_serving(socket: &Path) -> bool {
    strata_client::call_within(
        socket,
        "daemon_status",
        json!({"verify": false}),
        strata_client::Kind::Read,
        Duration::from_secs(2),
    )
    .is_ok()
}

/// Bootstrap the current bundled daemon when an upgrade left it down.
/// Returns whether a re-registration was attempted.
pub fn recover_sync(
    home: &Path,
    socket: &Path,
    service: &dyn ServiceManager,
    bundle: RegistrationStamp,
) -> Result<bool, GuiError> {
    let serving = daemon_is_serving(socket);
    let disabled = service.print_disabled(AGENT_LABEL).unwrap_or(false);
    let has_plist = plist_for_home(home).is_file();
    if serving {
        if let Ok(status) = strata_client::call_within(
            socket,
            "daemon_status",
            json!({"verify": false}),
            strata_client::Kind::Read,
            Duration::from_secs(2),
        ) && status["version"].as_str() == Some(bundle.version.as_str())
        {
            let _ = write_stamp(home, &bundle);
        }
        return Ok(false);
    }
    if !should_start_down_daemon_after_upgrade(
        serving,
        has_plist,
        disabled,
        read_stamp(home).as_ref(),
        &bundle,
    ) {
        return Ok(false);
    }
    reregister_down_daemon(service, &plist_for_home(home))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GuiError;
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
            Some(&old()),
            &bundle()
        ));
        assert!(should_start_down_daemon_after_upgrade(
            false,
            true,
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
            Some(&old()),
            &bundle()
        ));
        assert!(!should_start_down_daemon_after_upgrade(
            false,
            true,
            true,
            Some(&old()),
            &bundle()
        ));
        assert!(!should_start_down_daemon_after_upgrade(
            false,
            false,
            false,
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
        plist: PathBuf,
        trace: Mutex<Vec<&'static str>>,
    }

    impl ServiceManager for FakeService {
        fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
            assert_eq!(label, AGENT_LABEL);
            match *self.state.lock().unwrap() {
                AgentState::Loaded => Ok(Some(format!(
                    "gui/501/{AGENT_LABEL} = {{\n\tpath = {}\n}}",
                    self.plist.display()
                ))),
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
            self.trace.lock().unwrap().push("bootout");
            *self.state.lock().unwrap() = AgentState::Installed;
            Ok(())
        }
        fn enable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("enable");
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
        let service = FakeService {
            state: Mutex::new(AgentState::Loaded),
            plist: plist.clone(),
            trace: Mutex::new(Vec::new()),
        };
        reregister_down_daemon(&service, &plist).unwrap();
        assert_eq!(
            *service.trace.lock().unwrap(),
            ["disable", "bootout", "enable", "bootstrap"]
        );
    }

    #[test]
    fn an_unloaded_job_is_bootstrapped() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("com.gwd.git-stratad.plist");
        fs::write(&plist, b"plist").unwrap();
        let service = FakeService {
            state: Mutex::new(AgentState::Installed),
            plist: plist.clone(),
            trace: Mutex::new(Vec::new()),
        };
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
