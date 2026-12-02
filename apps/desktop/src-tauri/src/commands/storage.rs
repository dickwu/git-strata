use serde_json::Value;
use tauri::State;

use crate::daemon::Read;
use crate::error::GuiError;
use crate::state::AppState;

#[tauri::command]
pub async fn du(state: State<'_, AppState>) -> Result<Value, GuiError> {
    state.read(Read::Du).await
}

/// Cancel the size scan in flight (feature `du.cancel`; the renderer shows
/// the button only when the daemon lists it).
#[tauri::command]
pub async fn du_cancel(state: State<'_, AppState>) -> Result<Value, GuiError> {
    state.du_cancel().await
}
