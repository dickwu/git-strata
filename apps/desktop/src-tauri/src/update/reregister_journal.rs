//! Journaled re-register (fable report Rule 4). Every re-register writes
//! `update.json.reregister` before it disables the label, so a quit, crash
//! or late `disable` between `disable` and `enable` is never read as the
//! user's intent. The record is reconciled (label enabled again, the job
//! bootstrapped if it is not loaded) under the lifecycle lock before any
//! Start or supervisor pass, and `require_idle` refuses while it exists.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use strata_types::Code;

use super::txn::TxnStore;
use crate::error::GuiError;
use crate::service::{AGENT_LABEL, ServiceManager};

pub const KEY: &str = "reregister";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn pending_error() -> GuiError {
    GuiError::new(
        Code::Busy,
        "A daemon re-registration has not finished",
        json!({"reason": "reregister_pending"}),
    )
}

/// The open record, if any.
pub fn pending(store: &TxnStore) -> Result<Option<Value>, GuiError> {
    Ok(store
        .document()?
        .get(KEY)
        .filter(|value| !value.is_null())
        .cloned())
}

/// Write the record before `disable`. A failed disabled-state read stops
/// here, before anything changed.
pub fn begin(store: &TxnStore, service: &dyn ServiceManager, plist: &Path) -> Result<(), GuiError> {
    let was_enabled = !service.print_disabled(AGENT_LABEL)?;
    begin_known(store, was_enabled, plist)
}

/// [`begin`] for a caller that already verified the label's state.
pub fn begin_known(store: &TxnStore, was_enabled: bool, plist: &Path) -> Result<(), GuiError> {
    store.edit_document(|document| {
        if document.get(KEY).is_some_and(|value| !value.is_null()) {
            return Err(pending_error());
        }
        document.insert(
            KEY.into(),
            json!({
                "phase": "disabling",
                "was_enabled": was_enabled,
                "plist": plist.display().to_string(),
                "requested_ms": now_ms(),
            }),
        );
        Ok(())
    })
}

/// Advance on an observed effect (`booted_out` once launchd dropped the job).
pub fn advance(store: &TxnStore, phase: &str) -> Result<(), GuiError> {
    store.edit_document(|document| {
        if let Some(Value::Object(record)) = document.get_mut(KEY) {
            record.insert("phase".into(), json!(phase));
        }
        Ok(())
    })
}

pub fn clear(store: &TxnStore) -> Result<(), GuiError> {
    store.edit_document(|document| {
        document.remove(KEY);
        Ok(())
    })
}

/// After a failure past `disable`: re-enable, and close the record only
/// when the enable succeeded; otherwise the next Start or supervisor pass
/// reconciles it.
pub fn unwind(store: &TxnStore, service: &dyn ServiceManager) {
    if service.enable(AGENT_LABEL).is_ok() && settled_enabled(service) {
        let _ = clear(store);
    }
}

/// The label reads enabled and no `disable` of it can still land (a
/// timed-out one keeps running). Any failed read counts as unsettled.
fn settled_enabled(service: &dyn ServiceManager) -> bool {
    matches!(service.disable_outstanding(AGENT_LABEL), Ok(false))
        && matches!(service.print_disabled(AGENT_LABEL), Ok(false))
}

/// Finish an interrupted re-register. Caller holds the lifecycle lock.
/// Returns whether there was a record. The record guards the disable
/// fence, so it closes once the label is observed enabled again (or was
/// disabled before the flow began); loading the job is then best effort,
/// and a job that stays unloaded is the supervisor's ordinary case.
pub fn reconcile(
    store: &TxnStore,
    service: &dyn ServiceManager,
    plist: &Path,
) -> Result<bool, GuiError> {
    let Some(record) = pending(store)? else {
        return Ok(false);
    };
    let was_enabled = record["was_enabled"] != json!(false);
    if was_enabled {
        // A `disable` that timed out (ours, or an earlier process's) can
        // land after our enable: keep the record until none is running. A
        // record whose disable never ran finds none and closes.
        if service.disable_outstanding(AGENT_LABEL)? {
            return Err(pending_error());
        }
        service.enable(AGENT_LABEL)?;
        if service.disable_outstanding(AGENT_LABEL)? || service.print_disabled(AGENT_LABEL)? {
            return Err(pending_error());
        }
    }
    clear(store)?;
    if was_enabled && service.print(AGENT_LABEL)?.is_none() && plist.is_file() {
        service.bootstrap(plist)?;
    }
    Ok(true)
}
