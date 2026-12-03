//! Journaled re-register (fable report Rule 4). Every re-register writes
//! `update.json.reregister` before it disables the label, so a quit, crash
//! or late `disable` between `disable` and `enable` is never read as the
//! user's intent. The record is reconciled (label enabled again) under the
//! lifecycle lock before any Start or supervisor pass, which then decide
//! whether to load the job; `require_idle` refuses while it exists.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use strata_types::Code;

use super::txn::TxnStore;
use crate::error::GuiError;
use crate::service::{AGENT_LABEL, Landing, ServiceManager};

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

/// The update or Move journal that owns the label, if one is open.
fn other_owner(document: &serde_json::Map<String, Value>) -> Option<&'static str> {
    ["txn", "move"]
        .into_iter()
        .find(|key| document.get(*key).is_some_and(|value| !value.is_null()))
}

fn owned_error(owner: &str) -> GuiError {
    let (reason, message) = if owner == "move" {
        ("move_in_progress", "A daemon move has not finished")
    } else {
        ("update_in_progress", "An app update has not finished")
    };
    GuiError::new(Code::Busy, message, json!({"reason": reason}))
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
pub fn begin(
    store: &TxnStore,
    service: &dyn ServiceManager,
    plist: &Path,
    config_dir: &Path,
) -> Result<(), GuiError> {
    let was_enabled = !service.print_disabled(AGENT_LABEL)?;
    begin_known(store, was_enabled, plist, config_dir)
}

/// [`begin`] for a caller that already verified the label's state. Also
/// records [`UNLOAD_KEY`]: the app is about to unload the job itself.
pub fn begin_known(
    store: &TxnStore,
    was_enabled: bool,
    plist: &Path,
    config_dir: &Path,
) -> Result<(), GuiError> {
    open_record(
        store,
        "disabling",
        was_enabled,
        plist,
        Some(config_dir),
        false,
    )
}

/// Codex r3 #3: a bootstrap of an already-unloaded job is journaled too
/// (a timed-out child can land late). Codex l2r2 #4: it records launch
/// evidence with the shutdown baseline as well (`kind: bootstrap`): the
/// app did not unload this job, but once its launch may have landed, a
/// later unload with no new shutdown is someone else's bootout.
pub fn begin_bootstrap(store: &TxnStore, plist: &Path, config_dir: &Path) -> Result<(), GuiError> {
    open_record(store, BOOTSTRAPPING, true, plist, Some(config_dir), true)
}

/// The phase of a [`begin_bootstrap`] record: this flow never disabled the
/// label, so its recovery never enables it (Codex l2r1 #4).
const BOOTSTRAPPING: &str = "bootstrapping";

fn bootstrap_only(record: &Value) -> bool {
    record["phase"] == json!(BOOTSTRAPPING)
}

fn open_record(
    store: &TxnStore,
    phase: &str,
    was_enabled: bool,
    plist: &Path,
    unload_evidence: Option<&Path>,
    bootstrap_kind: bool,
) -> Result<(), GuiError> {
    let prior = unload_evidence.map(super::registration::last_shutdown_identity);
    store.edit_document(|document| {
        if document.get(KEY).is_some_and(|value| !value.is_null()) {
            return Err(pending_error());
        }
        // One owner of the label at a time: an install or Move journal
        // owns it until its own recovery closes it.
        if let Some(owner) = other_owner(document) {
            return Err(owned_error(owner));
        }
        document.insert(
            KEY.into(),
            json!({
                "phase": phase,
                "was_enabled": was_enabled,
                "plist": plist.display().to_string(),
                "requested_ms": now_ms(),
            }),
        );
        if let Some(prior) = prior {
            let mut evidence = json!({
                "prior_shutdown": prior,
                "after_unload": null,
                "plist": plist.display().to_string(),
                "at_ms": now_ms(),
            });
            if bootstrap_kind {
                evidence["kind"] = json!(BOOTSTRAP_KIND);
            }
            document.insert(UNLOAD_KEY.into(), evidence);
        }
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

/// `booted_out`, plus the shutdown record seen once the app's own bootout
/// was confirmed (a daemon that was still exiting may have written one).
pub fn advance_unloaded(store: &TxnStore, config_dir: &Path) -> Result<(), GuiError> {
    let after = super::registration::last_shutdown_identity(config_dir);
    store.edit_document(|document| {
        if let Some(Value::Object(record)) = document.get_mut(KEY) {
            record.insert("phase".into(), json!("booted_out"));
        }
        if let Some(Value::Object(evidence)) = document.get_mut(UNLOAD_KEY) {
            evidence.insert("after_unload".into(), json!(after));
        }
        Ok(())
    })
}

/// Codex r3 #2: evidence that the app itself unloaded the job, kept past the
/// re-register record (a crash right after its clear keeps it). Not an
/// owner: nothing waits on it. Start removes it; the next unload replaces it.
pub const UNLOAD_KEY: &str = "app_unload";

/// The last unload was the app's, the app has not loaded the job again since,
/// and no daemon has shut down since: the current `last_shutdown.json` is the
/// one seen when the app began, or right after its bootout. A missing record
/// or identity proves nothing. Slice 1b: once the app's bootstrap landed
/// (`bootstrapped`), a later unload with no new shutdown is someone else's
/// bootout of a loaded job that was not running (an old CLI), so it holds.
pub fn app_unloaded(store: &TxnStore, config_dir: &Path) -> bool {
    let Some(current) = super::registration::last_shutdown_identity(config_dir) else {
        return false;
    };
    let Ok(document) = store.document() else {
        return false;
    };
    let Some(evidence) = document.get(UNLOAD_KEY).filter(|v| v.is_object()) else {
        return false;
    };
    // Codex l2r2 #4: a bootstrap-only record never unloaded anything, and
    // a launch that may have landed means the app loaded the job since.
    evidence["bootstrapped"] != json!(true)
        && evidence["kind"] != json!(BOOTSTRAP_KIND)
        && evidence["launch"] != json!(DISPATCHED)
        && ["prior_shutdown", "after_unload"]
            .iter()
            .any(|key| evidence[*key].as_str() == Some(current.as_str()))
}

/// Codex l2r1 #3: the app's bootstrap after its own unload landed
/// (`bootstrapped`) and no daemon has shut down since: the shutdown record
/// is still the one seen when the app began or right after its bootout
/// (none on both sides counts as the same). A job unloaded now was booted
/// out by someone else before its process ran or recorded anything (a
/// 0.3.4–0.3.6 CLI), whatever the earlier shutdown's mode (`restart`,
/// `hold` or absent), so it stays down until Start. Codex l2r2 #4: the
/// same holds for the supervisor's first bootstrap of a job that was not
/// loaded, and for a launch whose outcome is uncertain (dispatched, then
/// the app died or the child outlived its deadline): it may have landed.
pub fn external_unload(store: &TxnStore, config_dir: &Path) -> bool {
    let Ok(document) = store.document() else {
        return false;
    };
    let Some(evidence) = document.get(UNLOAD_KEY).filter(|v| v.is_object()) else {
        return false;
    };
    if evidence["bootstrapped"] != json!(true) && evidence["launch"] != json!(DISPATCHED) {
        return false;
    }
    let current = super::registration::last_shutdown_identity(config_dir);
    let after = evidence["after_unload"].as_str();
    current.as_deref() == evidence["prior_shutdown"].as_str()
        || (after.is_some() && current.as_deref() == after)
}

/// Evidence `kind` of a [`begin_bootstrap`] record: no unload by the app.
const BOOTSTRAP_KIND: &str = "bootstrap";

/// Evidence `launch` once the launch was dispatched and its outcome is not
/// known yet (Codex l2r2 #4): written inside the gated dispatch, right
/// before the launchctl call, so an app that dies at any later point
/// leaves it.
const DISPATCHED: &str = "dispatched";

/// Evidence `launch` once the launch is known not to have landed.
const NOT_LANDED: &str = "failed";

/// Record that the journaled launch is being dispatched now. Called inside
/// the gated dispatch, right before `bootstrap`; a failed write dispatches
/// nothing (the caller returns the error).
pub fn mark_dispatched(store: &TxnStore) -> Result<(), GuiError> {
    set_launch(store, DISPATCHED)
}

fn set_launch(store: &TxnStore, launch: &str) -> Result<(), GuiError> {
    store.edit_document(|document| {
        if let Some(Value::Object(evidence)) = document.get_mut(UNLOAD_KEY) {
            evidence.insert("launch".into(), json!(launch));
        }
        Ok(())
    })
}

/// The journaled launch returned an error. A job launchd has now was
/// loaded by it (`bootstrapped`). It did not land when nothing was
/// dispatched, or when no launchctl child can still land it and launchd
/// has no job: the evidence then stops claiming a launch, and the next
/// supervisor pass may start the job. Otherwise (a child past its deadline,
/// a failed read) the outcome stays uncertain and an unloaded job holds
/// until Start, like a landed one.
pub fn launch_failed(
    store: &TxnStore,
    service: &dyn ServiceManager,
    dispatched: bool,
    error: &GuiError,
) {
    match crate::service::landing_after_error(service, dispatched, error) {
        Landing::NotLanded => {
            let _ = set_launch(store, NOT_LANDED);
        }
        Landing::Landed => {
            let _ = mark_bootstrapped(store);
        }
        Landing::Uncertain => {}
    }
}

/// The app's bootstrap after its own unload succeeded: from here the job is
/// loaded, and the unload evidence no longer explains an unloaded job.
pub fn mark_bootstrapped(store: &TxnStore) -> Result<(), GuiError> {
    store.edit_document(|document| {
        if let Some(Value::Object(evidence)) = document.get_mut(UNLOAD_KEY) {
            evidence.insert("bootstrapped".into(), json!(true));
        }
        Ok(())
    })
}

/// Codex l2r3 #3: a job the app itself loaded (and verified, or saw
/// loaded) is gone from launchd, unloaded by someone else before its daemon
/// recorded anything (a 0.3.4-0.3.6 CLI stop records no intent). The flow
/// that saw it closes; this evidence keeps the supervisor from starting the
/// job again ([`external_unload`]: the app's launch landed and no daemon
/// has shut down since) until the user's Start forgets it.
pub fn note_external_stop(store: &TxnStore, config_dir: &Path) -> Result<(), GuiError> {
    let prior = super::registration::last_shutdown_identity(config_dir);
    note_stop(store, prior, None)
}

/// Codex l3r1 #3: [`note_external_stop`] for a flow that saw the job loaded
/// earlier (Start watching an old process, a supervisor pass between its
/// two reads) and then found it gone. Both the shutdown record seen at that
/// observation (`baseline`) and the current one count as "no daemon shut
/// down since", so the stop holds whether the old process recorded its
/// exit before or after the bootout, also across a relaunch.
pub fn note_external_stop_since(
    store: &TxnStore,
    config_dir: &Path,
    baseline: Option<&str>,
) -> Result<(), GuiError> {
    let now = super::registration::last_shutdown_identity(config_dir);
    note_stop(store, baseline.map(str::to_owned), now)
}

fn note_stop(
    store: &TxnStore,
    prior: Option<String>,
    after: Option<String>,
) -> Result<(), GuiError> {
    store.edit_document(|document| {
        document.insert(
            UNLOAD_KEY.into(),
            json!({
                "prior_shutdown": prior,
                "after_unload": after,
                "kind": BOOTSTRAP_KIND,
                "bootstrapped": true,
                "at_ms": now_ms(),
            }),
        );
        Ok(())
    })
}

/// The user asked to start: earlier unload evidence no longer matters.
pub fn forget_unload(store: &TxnStore) -> Result<(), GuiError> {
    store.edit_document(|document| {
        document.remove(UNLOAD_KEY);
        Ok(())
    })
}

/// Close the record once no label mutation can still land; otherwise keep it
/// for [`reconcile`] (Codex r3 #3).
pub fn settle(store: &TxnStore, service: &dyn ServiceManager) {
    if matches!(service.mutation_outstanding(AGENT_LABEL), Ok(false)) {
        let _ = clear(store);
    }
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
    let record = pending(store).ok().flatten();
    // A bootstrap-only flow never disabled the label: nothing to undo.
    if record.as_ref().is_some_and(bootstrap_only) {
        settle(store, service);
        return;
    }
    // A label that was disabled before the flow began stays disabled.
    let was_enabled = record.is_none_or(|record| record["was_enabled"] != json!(false));
    if !was_enabled {
        let _ = clear(store);
        return;
    }
    if service.enable(AGENT_LABEL).is_ok() && settled_enabled(service) {
        let _ = clear(store);
    }
}

/// The label reads enabled and no `disable` of it can still land (a
/// timed-out one keeps running). Any failed read counts as unsettled.
fn settled_enabled(service: &dyn ServiceManager) -> bool {
    matches!(service.mutation_outstanding(AGENT_LABEL), Ok(false))
        && matches!(service.print_disabled(AGENT_LABEL), Ok(false))
}

/// Finish an interrupted re-register. Caller holds the lifecycle lock.
/// Returns whether there was a record. Who unloaded the job is not decided
/// here: [`UNLOAD_KEY`] outlives this record (Codex r3 #2). The record guards the disable
/// fence, so it closes once the label is observed enabled again (or was
/// disabled before the flow began). It never loads the job.
pub fn reconcile(store: &TxnStore, service: &dyn ServiceManager) -> Result<bool, GuiError> {
    let document = store.document()?;
    let Some(record) = document.get(KEY).filter(|value| !value.is_null()).cloned() else {
        return Ok(false);
    };
    // An install or Move journal owns the label (it may be disabled on
    // purpose as its fence): leave both to that flow's own recovery.
    if let Some(owner) = other_owner(&document) {
        return Err(owned_error(owner));
    }
    // Codex l2r1 #4: a bootstrap-only record never disabled the label, so
    // it only waits for its child: any disable seen now is someone else's
    // fence (a Move's, or the user's) and stays.
    if bootstrap_only(&record) {
        if service.mutation_outstanding(AGENT_LABEL)? {
            return Err(pending_error());
        }
        clear(store)?;
        return Ok(true);
    }
    let was_enabled = record["was_enabled"] != json!(false);
    if was_enabled {
        // A `disable` that timed out (ours, or an earlier process's) can
        // land after our enable: keep the record until none is running. A
        // record whose disable never ran finds none and closes.
        if service.mutation_outstanding(AGENT_LABEL)? {
            return Err(pending_error());
        }
        service.enable(AGENT_LABEL)?;
        if service.mutation_outstanding(AGENT_LABEL)? || service.print_disabled(AGENT_LABEL)? {
            return Err(pending_error());
        }
    }
    clear(store)?;
    // Loading the job is left to the caller: Start loads it (the user asked)
    // and the supervisor's table decides, so a CLI stop issued after an
    // interrupted bootstrap is never reversed here.
    Ok(true)
}
