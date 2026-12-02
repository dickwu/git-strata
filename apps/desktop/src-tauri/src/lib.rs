//! Git Strata desktop (docs/modules/gui.md). P1: the shell, the Daemon
//! screen and the session list / detail over existing read methods, the
//! menu-bar item, single instance.

pub mod autostart;
pub mod daemon;
pub mod error;
pub mod lifecycle;
pub mod service;
pub mod socket;
pub mod state;
pub mod tray_model;
pub mod tray_snapshot;

mod commands;
mod tray;
pub mod tray_assets;
#[cfg(target_os = "macos")]
mod tray_mac;
pub mod tray_palette;
pub mod update;

use std::time::Duration;

use tauri::{AppHandle, Manager, RunEvent, Runtime, WindowEvent};

use crate::daemon::Daemon;

/// The display name (tray, menus, window title). tauri.conf.json carries the
/// same string as productName and the window title, which names the .app
/// bundle and Info.plist CFBundleName / CFBundleDisplayName; the test
/// `app_name_matches_tauri_conf` keeps them together. The bundle identifier,
/// LaunchAgent label and binary names stay `git-strata`.
pub const APP_NAME: &str = "GIT STRATA";
use crate::state::AppState;

/// `lifecycle::Shell` over the real window and activation policy.
pub(crate) struct TauriShell<R: Runtime>(pub AppHandle<R>);

impl<R: Runtime> lifecycle::Shell for TauriShell<R> {
    fn show_window(&self) {
        if let Some(w) = self.0.get_webview_window("main") {
            let _ = w.show();
        }
    }
    fn unminimize_window(&self) {
        if let Some(w) = self.0.get_webview_window("main") {
            let _ = w.unminimize();
        }
    }
    fn focus_window(&self) {
        if let Some(w) = self.0.get_webview_window("main") {
            let _ = w.set_focus();
        }
    }
    fn hide_window(&self) {
        if let Some(w) = self.0.get_webview_window("main") {
            let _ = w.hide();
        }
    }
    fn set_regular(&self, regular: bool) {
        #[cfg(target_os = "macos")]
        {
            let p = if regular {
                tauri::ActivationPolicy::Regular
            } else {
                tauri::ActivationPolicy::Accessory
            };
            let _ = self.0.set_activation_policy(p);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = regular;
    }
}

/// Second launch, Dock reopen, tray "Open": show the window and let the
/// supervisor start a down daemon.
pub(crate) fn open_window<R: Runtime>(app: &AppHandle<R>) {
    lifecycle::bring_to_front(&TauriShell(app.clone()));
    update::supervise(app);
}

/// Consecutive `daemon_status` polls that found the daemon down (no socket
/// or nothing listening); any other outcome resets the count.
fn next_down_count(downs: u32, result: &Result<serde_json::Value, error::GuiError>) -> u32 {
    match result {
        Err(e) if e.reason() == Some("daemon_down") => downs.saturating_add(1),
        _ => 0,
    }
}

pub fn run() {
    let builder = tauri::Builder::default()
        // First, so a second launch exits before it builds anything else.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if !autostart::launched_at_login(&argv) {
                open_window(app)
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_updater::Builder::new().build());
    // UI automation for development only (gui.md G4): needs both the
    // dev-connector feature (`bun run tauri:dev`) and a debug build.
    #[cfg(all(feature = "dev-connector", debug_assertions))]
    let builder = builder.plugin(tauri_plugin_connector::init());
    let app = builder
        .manage(AppState::new(socket::default_socket().map(Daemon::new)))
        .setup(|app| {
            let handle = app.handle().clone();
            #[cfg(target_os = "macos")]
            update::start(&handle);
            #[cfg(not(target_os = "macos"))]
            handle.manage(service::Starter::from_env());
            handle.manage(autostart::Autostart::live());
            tray::install(&handle)?;
            let args: Vec<String> = std::env::args().collect();
            lifecycle::apply_initial_visibility(
                &TauriShell(handle.clone()),
                autostart::launched_at_login(&args),
            );
            let h = handle.clone();
            app.state::<AppState>().set_on_change(move || {
                let _ = tray::refresh(&h);
            });
            // Independent tasks: a long status{all} never stalls liveness.
            for kind in [
                daemon::Read::DaemonStatus,
                daemon::Read::Sessions,
                daemon::Read::DepsList,
            ] {
                let h = handle.clone();
                tauri::async_runtime::spawn(async move {
                    let mut downs = 0u32;
                    loop {
                        let state = h.state::<AppState>();
                        let visible = h
                            .get_webview_window("main")
                            .is_some_and(|w| w.is_visible().unwrap_or(false));
                        let now = tray_snapshot::Stamp::now();
                        let wait = state.snapshot().due_in(&kind, visible, now);
                        match wait {
                            Some(wait) if wait.is_zero() => {
                                let result = state.poll_read(kind.clone()).await;
                                if kind == daemon::Read::DaemonStatus {
                                    downs = next_down_count(downs, &result);
                                    if downs >= 2 {
                                        update::supervise(&h);
                                    }
                                }
                            }
                            // Recheck visibility/recovery at least every 5 s, while
                            // exact due times avoid 5 s quantization of the cadence.
                            Some(wait) => {
                                tokio::time::sleep_until(
                                    tokio::time::Instant::now() + wait.min(Duration::from_secs(5)),
                                )
                                .await
                            }
                            None => tokio::time::sleep(Duration::from_secs(5)).await,
                        }
                        // Missing HOME cannot advance last_attempt; avoid a busy loop.
                        if state.socket().is_none() {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                });
            }
            let h = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                loop {
                    tick.tick().await;
                    let _ = tray::refresh(&h);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                lifecycle::hide_to_tray(&TauriShell(window.app_handle().clone()));
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::health::daemon_status,
            commands::health::daemon_socket,
            commands::sessions::sessions_list,
            commands::sessions::session_status,
            commands::storage::du,
            commands::storage::du_cancel,
            commands::deps::deps_list,
            commands::deps::deps_approve,
            commands::service::legacy_agent,
            commands::service::daemon_start,
            commands::update_cmds::update_state,
            commands::update_cmds::update_check,
            commands::update_cmds::update_install,
            commands::update_cmds::update_cancel,
            commands::update_cmds::daemon_restart,
            commands::update_cmds::daemon_move_into_app,
            commands::update_cmds::daemon_setup,
            commands::update_cmds::cli_link_install,
            commands::update_cmds::cli_link_replace_formula,
            commands::update_cmds::update_rollback,
            commands::autostart::login_item_status,
            commands::autostart::login_item_set,
        ])
        .build(tauri::generate_context!())
        .unwrap_or_else(|e| panic!("error while building {APP_NAME}: {e}"));
    app.run(|app, event| {
        #[cfg(target_os = "macos")]
        if let RunEvent::Reopen { .. } = event {
            open_window(app);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app, event);
    });
}

#[cfg(test)]
mod tests {
    use super::APP_NAME;

    #[test]
    fn two_down_polls_in_a_row_wake_the_supervisor() {
        use crate::error::GuiError;
        let down: Result<serde_json::Value, GuiError> = Err(GuiError::new(
            strata_types::Code::Unknown,
            "down",
            serde_json::json!({"reason": "daemon_down"}),
        ));
        let busy: Result<serde_json::Value, GuiError> = Err(GuiError::new(
            strata_types::Code::Busy,
            "busy",
            serde_json::json!({"reason": "too_many_open_files"}),
        ));
        let up: Result<serde_json::Value, GuiError> = Ok(serde_json::json!({}));
        let mut downs = 0;
        downs = super::next_down_count(downs, &down);
        assert_eq!(downs, 1);
        downs = super::next_down_count(downs, &down);
        assert_eq!(downs, 2);
        // A reply of any kind, Busy included, means the daemon is up.
        assert_eq!(super::next_down_count(downs, &busy), 0);
        assert_eq!(super::next_down_count(downs, &up), 0);
    }

    #[test]
    fn app_name_matches_tauri_conf() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(APP_NAME, "GIT STRATA");
        assert_eq!(conf["productName"], APP_NAME);
        assert_eq!(conf["app"]["windows"][0]["title"], APP_NAME);
        // The rename is display-only.
        assert_eq!(conf["identifier"], "io.github.dickwu.git-strata");
        assert_eq!(conf["app"]["windows"][0]["visible"], false);
    }

    #[test]
    fn updater_config_requires_a_signed_version() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater: tauri_plugin_updater::Config =
            serde_json::from_value(conf["plugins"]["updater"].clone()).unwrap();
        assert!(!updater.pubkey.is_empty());
        assert!(updater.require_signed_version);
        assert_eq!(conf["bundle"]["createUpdaterArtifacts"], false);
    }

    /// t79u: the single-instance plugin must be the first plugin registered
    /// (its docs require it), so a second launch exits before anything else
    /// starts, and it must not depend on the dev-connector feature.
    #[test]
    fn single_instance_registered_first() {
        let src = include_str!("lib.rs");
        let run = &src[src.find("pub fn run()").unwrap()..];
        let first = run.find(".plugin(").unwrap();
        assert!(
            run[first..].starts_with(".plugin(tauri_plugin_single_instance::init("),
            "first plugin in run() must be single-instance"
        );
        let connector = run.find("tauri_plugin_connector::init()").unwrap();
        assert!(first < connector);
        let cfg = &run[..first];
        assert!(
            !cfg.contains("dev-connector"),
            "single-instance must not be feature-gated"
        );
    }

    /// The plugin's lock (macOS: /tmp/<identifier>_si.sock) is keyed by the
    /// bundle identifier, so the dev statusbar build
    /// (io.github.dickwu.git-strata.statusbar) is a separate instance.
    /// The app ACL (build.rs `APP_COMMANDS`) lists every registered command,
    /// and capabilities/default.json grants each to the main window only;
    /// with an app manifest Tauri refuses any command not granted.
    #[test]
    fn every_command_is_in_the_app_acl_for_main_only() {
        let lib = include_str!("lib.rs");
        let h = &lib[lib.find("generate_handler![").unwrap()..];
        let h = &h[..h.find("])").unwrap()];
        let registered: Vec<&str> = h
            .lines()
            .filter_map(|l| l.trim().strip_suffix(','))
            .filter_map(|l| l.rsplit("::").next())
            .collect();
        assert_eq!(registered.len(), 22);
        let build = include_str!("../build.rs");
        let cap: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        assert_eq!(cap["windows"], serde_json::json!(["main"]));
        let perms: Vec<&str> = cap["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.as_str())
            .collect();
        for c in &registered {
            assert!(
                build.contains(&format!("\"{c}\"")),
                "{c} missing from build.rs APP_COMMANDS"
            );
            let allow = format!("allow-{}", c.replace('_', "-"));
            assert!(
                perms.contains(&allow.as_str()),
                "{allow} missing from default.json"
            );
        }
        // Check privileged commands against the development capability as well.
        for p in [
            "allow-daemon-start",
            "allow-legacy-agent",
            "allow-deps-approve",
            "allow-update-install",
            "allow-update-cancel",
            "allow-daemon-restart",
            "allow-daemon-move-into-app",
            "allow-daemon-setup",
            "allow-cli-link-install",
            "allow-cli-link-replace-formula",
            "allow-update-rollback",
            "allow-login-item-status",
            "allow-login-item-set",
        ] {
            assert!(!include_str!("../capabilities-dev/dev-connector.json").contains(p));
        }
    }

    /// gui-approve §4.7: the commands carry identifiers only. No field or
    /// argument could stand for "the human already confirmed"; the gate is
    /// the daemon's own prompt (G1).
    #[test]
    fn commands_have_no_confirmation_bypass_field() {
        let sources = [
            ("deps.rs", include_str!("commands/deps.rs")),
            ("health.rs", include_str!("commands/health.rs")),
            ("sessions.rs", include_str!("commands/sessions.rs")),
            ("storage.rs", include_str!("commands/storage.rs")),
            ("service.rs", include_str!("commands/service.rs")),
            ("mod.rs", include_str!("commands/mod.rs")),
            ("update_cmds.rs", include_str!("commands/update_cmds.rs")),
            ("autostart.rs", include_str!("commands/autostart.rs")),
        ];
        let words = |src: &str| {
            src.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>()
        };
        for (f, src) in sources {
            for w in words(src) {
                for bad in ["confirmed", "token", "approved", "force"] {
                    assert!(
                        !w.split('_').any(|p| p == bad),
                        "{f}: identifier `{w}` contains `{bad}`"
                    );
                }
            }
        }
        // The approve command takes exactly the window, the state, the id
        // and the session list.
        let deps = include_str!("commands/deps.rs");
        let f = &deps[deps.find("pub async fn deps_approve(").unwrap()..];
        let args = &f[..f.find(") ->").unwrap()];
        let names: Vec<&str> = args
            .lines()
            .skip(1)
            .filter_map(|l| l.trim().split(':').next())
            .filter(|n| !n.is_empty())
            .collect();
        assert_eq!(names, ["window", "state", "proposal", "sessions"]);
    }

    /// The one daemon write is `deps_approve`, sent from daemon.rs only;
    /// the tray (G7) and every other module only read.
    #[test]
    fn deps_approve_is_the_only_write() {
        let write = ["Kind::", "Write"].concat();
        let daemon = include_str!("daemon.rs");
        assert_eq!(daemon.matches(&write).count(), 1);
        for (f, src) in [
            ("tray.rs", include_str!("tray.rs")),
            ("tray_model.rs", include_str!("tray_model.rs")),
            ("state.rs", include_str!("state.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("service/mod.rs", include_str!("service/mod.rs")),
        ] {
            assert!(!src.contains(&write), "{f}");
        }
        let tray = include_str!("tray.rs");
        assert!(!tray.contains("deps_approve"));
        assert!(!include_str!("tray_model.rs").contains("deps_approve"));
    }

    #[test]
    fn single_instance_key_is_the_identifier() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let key = |id: &str| format!("/tmp/{}_si.sock", id.replace(['.', '-'], "_"));
        let main = key(conf["identifier"].as_str().unwrap());
        assert_eq!(main, "/tmp/io_github_dickwu_git_strata_si.sock");
        assert_ne!(main, key("io.github.dickwu.git-strata.statusbar"));
    }
}
