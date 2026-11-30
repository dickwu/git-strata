//! The one idle test of a drain, for every client of `drain`. A daemon with
//! `daemon.seal_check` computes it itself (`daemon_status.seal_check`, the
//! same predicate its seal runs); for an older daemon the client builds the
//! best view it can from `inflight`, `holds` and `queues`, and the seal reply
//! stays the authority.

use serde_json::{Value, json};
use strata_types::{Code, StrataError};

/// What a `daemon_status` says about a seal right now.
#[derive(Clone, Debug, PartialEq)]
pub struct DrainIdle {
    pub idle: bool,
    /// What blocks the seal, as the daemon's `seal_check.blockers` objects
    /// (`kind`: `request`, `background_pass`, `repo_lock`, `session_queue`).
    pub blockers: Vec<Value>,
    /// Blockers the daemon did not list (it caps the list).
    pub more: u64,
    /// True when the daemon computed it (`daemon.seal_check`): `idle` then
    /// means a seal would pass at that instant. False for the legacy view,
    /// which can miss background passes (`idle` may be true while the seal
    /// still answers `not_idle`).
    pub authoritative: bool,
}

fn status_error(what: &str) -> StrataError {
    StrataError::new(
        Code::Unknown,
        format!("the daemon status omitted {what}"),
    )
    .with_detail(json!({"reason": "drain_status", "field": what}))
}

fn has_seal_check(status: &Value) -> bool {
    status["features"]
        .as_array()
        .is_some_and(|f| f.iter().any(|v| v == "daemon.seal_check"))
        && status["seal_check"].is_object()
}

/// Whether a seal could pass now, from one `daemon_status` reply.
///
/// With `daemon.seal_check` this is the daemon's own answer. Otherwise it is
/// the legacy view: every in-flight write, every background hold on a repo
/// lock, and every session queue that has a holder (those daemons give no
/// origin there, and the holder may be background work).
pub fn drain_idle(status: &Value) -> Result<DrainIdle, StrataError> {
    if has_seal_check(status) {
        let check = &status["seal_check"];
        let idle = check["idle"]
            .as_bool()
            .ok_or_else(|| status_error("seal_check.idle"))?;
        let blockers = check["blockers"]
            .as_array()
            .ok_or_else(|| status_error("seal_check.blockers"))?
            .clone();
        return Ok(DrainIdle {
            idle,
            blockers,
            more: check["more"].as_u64().unwrap_or(0),
            authoritative: true,
        });
    }
    let mut blockers = Vec::new();
    for row in status["inflight"]
        .as_array()
        .ok_or_else(|| status_error("inflight"))?
    {
        let mut b = row.clone();
        b["kind"] = json!("request");
        blockers.push(b);
    }
    for hold in status["holds"]
        .as_array()
        .ok_or_else(|| status_error("holds"))?
    {
        if hold["origin"] == "background" {
            blockers.push(json!({
                "kind": "repo_lock", "repo": hold["repo"], "method": hold["method"],
                "session": hold["session"], "since": hold["since"], "configured": true,
            }));
        }
    }
    for queue in status["queues"].as_array().into_iter().flatten() {
        if !queue["holder"].is_null() {
            blockers.push(json!({
                "kind": "session_queue", "session": queue["session"],
                "method": queue["holder"], "since": queue["since"],
            }));
        }
    }
    Ok(DrainIdle {
        idle: blockers.is_empty(),
        blockers,
        more: 0,
        authoritative: false,
    })
}

/// The blockers a `not_idle` refusal names (`detail.blockers`); empty for a
/// daemon without `daemon.seal_check` or any other error.
pub fn not_idle_blockers(error: &StrataError) -> Vec<Value> {
    error
        .detail
        .as_ref()
        .and_then(|d| d["blockers"].as_array())
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(inflight: Value, holds: Value, queues: Value) -> Value {
        json!({"features": ["daemon.drain"], "inflight": inflight, "holds": holds, "queues": queues})
    }

    #[test]
    fn drain_idle_uses_seal_check_when_feature_present() {
        let status = json!({
            "features": ["daemon.drain", "daemon.seal_check"],
            // The legacy fields look idle: the daemon's own answer wins.
            "inflight": [], "holds": [], "queues": [],
            "seal_check": {"idle": false, "more": 2, "blockers": [
                {"kind": "background_pass", "name": "du_scan", "started_at": "2026-11-27T19:02:11Z"}
            ]},
        });
        let idle = drain_idle(&status).unwrap();
        assert!(!idle.idle && idle.authoritative);
        assert_eq!(idle.more, 2);
        assert_eq!(idle.blockers[0]["name"], "du_scan");
        let status = json!({
            "features": ["daemon.seal_check"],
            "seal_check": {"idle": true, "blockers": [], "more": 0},
        });
        let idle = drain_idle(&status).unwrap();
        assert!(idle.idle && idle.authoritative && idle.blockers.is_empty());
    }

    #[test]
    fn a_seal_check_without_the_feature_is_ignored_and_a_broken_one_is_an_error() {
        let mut status = legacy(json!([]), json!([]), json!([]));
        status["seal_check"] = json!({"idle": false, "blockers": []});
        assert!(!drain_idle(&status).unwrap().authoritative);
        let broken = json!({"features": ["daemon.seal_check"], "seal_check": {"blockers": []}});
        assert_eq!(
            drain_idle(&broken).unwrap_err().detail.unwrap()["field"],
            "seal_check.idle"
        );
    }

    #[test]
    fn drain_idle_legacy_matches_old_app_predicate_plus_queue_holders() {
        let idle = drain_idle(&legacy(json!([]), json!([]), json!([]))).unwrap();
        assert!(idle.idle && !idle.authoritative);
        // A request-origin hold does not block (the old predicate).
        let request_hold = json!([{"repo": "tool", "method": "sync", "origin": "request"}]);
        assert!(drain_idle(&legacy(json!([]), request_hold, json!([]))).unwrap().idle);
        let busy = drain_idle(&legacy(
            json!([{"method": "publish_plan", "phase": "running"}]),
            json!([{"repo": "tool", "method": "catch_up", "origin": "background", "since": "x"}]),
            json!([
                {"session": "s-a", "holder": "old_tree", "since": "y", "queued": []},
                {"session": "s-b", "holder": null, "since": null, "queued": ["sync"]},
            ]),
        ))
        .unwrap();
        assert!(!busy.idle && !busy.authoritative);
        let kinds: Vec<_> = busy.blockers.iter().map(|b| b["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["request", "repo_lock", "session_queue"]);
        assert_eq!(busy.blockers[0]["method"], "publish_plan");
        assert_eq!(busy.blockers[2]["method"], "old_tree");
    }

    #[test]
    fn legacy_status_without_inflight_or_holds_is_refused() {
        for (status, field) in [
            (json!({"holds": []}), "inflight"),
            (json!({"inflight": []}), "holds"),
        ] {
            let e = drain_idle(&status).unwrap_err();
            assert_eq!(e.detail.unwrap()["field"], field);
        }
    }

    #[test]
    fn not_idle_blockers_reads_detail_and_defaults_empty() {
        let e = StrataError::new(Code::Busy, "busy").with_detail(
            json!({"reason": "not_idle", "blockers": [{"kind": "request"}], "more": 0}),
        );
        assert_eq!(not_idle_blockers(&e), vec![json!({"kind": "request"})]);
        let old = StrataError::new(Code::Busy, "busy").with_detail(json!({"reason": "not_idle"}));
        assert!(not_idle_blockers(&old).is_empty());
        assert!(not_idle_blockers(&StrataError::new(Code::Busy, "x")).is_empty());
    }
}
