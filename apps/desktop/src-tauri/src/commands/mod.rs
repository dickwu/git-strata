//! gui.md §3.2: the commands the front end invokes. P1 has reads only,
//! over existing daemon methods (§8.1); every one returns the daemon's
//! `data` as is (typed replies arrive with P2's summary methods). S0 adds
//! `legacy_agent` and `daemon_start` (service.rs). Open at login adds
//! `login_item_status` and `login_item_set` (autostart.rs). gui-approve adds `deps_approve` (deps.rs), where
//! the daemon itself asks the human (Touch ID / password), and D11 adds `gc`
//! (storage.rs), which asks nobody. No other command writes through the daemon.

pub mod autostart;
pub mod deps;
pub mod health;
pub mod service;
pub mod sessions;
pub mod storage;
pub mod update_cmds;
