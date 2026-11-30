//! Open at login: read and write the login LaunchAgent. Main window only.

use tauri::{State, WebviewWindow};

use crate::autostart::{Autostart, LoginItemStatus};
use crate::error::GuiError;
use crate::service::main_only;

#[tauri::command]
pub fn login_item_status(
    window: WebviewWindow,
    autostart: State<'_, Autostart>,
) -> Result<LoginItemStatus, GuiError> {
    main_only(window.label())?;
    autostart.status()
}

#[tauri::command]
pub fn login_item_set(
    window: WebviewWindow,
    autostart: State<'_, Autostart>,
    enabled: bool,
) -> Result<LoginItemStatus, GuiError> {
    main_only(window.label())?;
    autostart.set(enabled)
}
