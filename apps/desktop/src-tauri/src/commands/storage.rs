use serde_json::Value;
use tauri::{State, WebviewWindow};

use crate::daemon::Read;
use crate::error::GuiError;
use crate::service::main_only;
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

/// What a gc would take, by count: the daemon's dry run, which changes
/// nothing (the renderer asks only a daemon that lists `gc.purge`).
#[tauri::command]
pub async fn gc_preview(state: State<'_, AppState>) -> Result<Value, GuiError> {
    state.read(Read::GcPreview).await
}

/// gui.md §5.5 (D11): run the guarded global gc. The renderer asks first in an
/// ordinary dialog; the daemon asks nobody. Main window only, like the other
/// non-read commands.
#[tauri::command]
pub async fn gc(window: WebviewWindow, state: State<'_, AppState>) -> Result<Value, GuiError> {
    main_only(window.label())?;
    state.gc().await
}
