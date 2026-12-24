use serde_json::Value;
use tauri::State;

use crate::daemon::Read;
use crate::error::GuiError;
use crate::state::AppState;

#[tauri::command]
pub async fn daemon_status(state: State<'_, AppState>) -> Result<Value, GuiError> {
    state.read(Read::DaemonStatus).await
}

/// The configured webhooks, for a session's detail (the renderer asks only a
/// daemon that lists `daemon_status.webhooks`). The daemon leaves out of the
/// answer whatever could be a secret.
#[tauri::command]
pub async fn webhooks(state: State<'_, AppState>) -> Result<Value, GuiError> {
    state.read(Read::Webhooks).await
}

/// What the daemon's long work goes through, for the views of its output (the
/// renderer asks only a daemon that lists `daemon_status.runs`).
#[tauri::command]
pub async fn runs(state: State<'_, AppState>) -> Result<Value, GuiError> {
    state.read(Read::Runs).await
}

/// The socket the GUI talks to, for the Daemon screen.
#[tauri::command]
pub fn daemon_socket(state: State<'_, AppState>) -> Result<String, GuiError> {
    state.socket().ok_or_else(GuiError::no_home)
}
