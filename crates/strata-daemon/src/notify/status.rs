//! `daemon_status.webhooks` (feature `daemon_status.webhooks`): the webhooks
//! in force, each with how its last delivery went, for a status window.
//!
//! What could be a secret stays out: everything after the host in the URL (a
//! path or query can be a token), the values of extra headers, and where the
//! signing key and the bearer token are read from. `webhook_test` has the
//! diagnostics.

use serde_json::{Value, json};
use strata_types::serde_rfc3339;

use super::endpoint;
use super::outbox::End;
use crate::Result;
use crate::startup::Core;

/// `{hooks, unavailable}`; daemon.md "Webhook status" describes each field.
pub(crate) fn status(core: &Core) -> Result<Value> {
    let _catalog = core.admit();
    let config = &core.snapshot()?.config;
    let notify = &core.notify;
    let queue = notify.lock();
    let now = notify.now();
    let hooks: Vec<Value> = config
        .webhooks
        .iter()
        .map(|(name, hook)| {
            json!({
                "name": name,
                "enabled": hook.enabled,
                "url": endpoint(hook),
                "events": hook.events,
                "queued": queue.waiting(name),
                "last": queue.last(name, now).map(delivery),
            })
        })
        .collect();
    Ok(json!({ "hooks": hooks, "unavailable": queue.unavailable }))
}

fn delivery(end: &End) -> Value {
    json!({
        "at": serde_rfc3339::format(&end.at).ok(),
        "event": end.event,
        "session": end.session,
        "outcome": end.outcome,
        "http_status": end.http_status,
        "error": end.error,
    })
}
