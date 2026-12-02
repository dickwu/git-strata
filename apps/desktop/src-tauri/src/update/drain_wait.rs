//! What the restart and the move flow share while they wait for a drain: the
//! pre-check that refuses before a lease, the verdict after the soft phase has
//! settled, the overall ceiling, and the progress state built from the
//! daemon's own idle test (`strata_client::drain_idle`).
//!
//! Policy: ask first, then judge. A daemon with the soft phase is asked to
//! pause its background passes before anything is judged; only a request
//! waiting on a person refuses up front. After [`SOFT_SETTLE`], work that
//! could not be paused (a request or a lock holder at least [`PRECHECK_LONG`]
//! old) refuses, still without a lease. A pausable pass never refuses: it
//! yields, and the wait for it is bounded by the ceiling. A daemon without the
//! soft phase keeps the age pre-check.

use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_client::DrainIdle;
use strata_types::{Code, serde_rfc3339};

use super::state::UpdateState;
use crate::error::GuiError;

/// Overall wait for a drain, monotonic, from the first lease. A re-acquire
/// after `lease_lost` does not reset it.
pub(super) const DRAIN_WAIT: Duration = Duration::from_secs(180);
/// A blocker at least this old makes the pre-check refuse before any lease,
/// so a long job never fences writes for a wait that cannot end soon. With
/// the soft phase it applies only to work that cannot be paused, after
/// [`SOFT_SETTLE`].
pub(super) const PRECHECK_LONG: Duration = Duration::from_secs(30);
/// How long the soft phase runs before what is left is judged. Passes stop
/// within one directory or one claim, so this is ample.
pub(super) const SOFT_SETTLE: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
pub(super) enum Precheck {
    /// Nothing old blocks: take the lease and wait.
    Ready,
    /// Something long-running (or a confirmation prompt) blocks. No lease.
    Busy(Vec<Value>),
}

/// When a blocker began: `started_at` for requests and passes, `since` for
/// lock and queue holders.
fn began(blocker: &Value) -> Option<SystemTime> {
    let text = blocker["started_at"]
        .as_str()
        .or(blocker["since"].as_str())?;
    serde_rfc3339::parse(text).ok()
}

fn is_long(blocker: &Value, now: SystemTime) -> bool {
    // A request waiting on a person has no deadline of its own.
    if is_confirming(blocker) {
        return true;
    }
    began(blocker).is_some_and(|at| now.duration_since(at).is_ok_and(|age| age >= PRECHECK_LONG))
}

fn is_confirming(blocker: &Value) -> bool {
    blocker["kind"] == "request" && blocker["phase"] == "confirming"
}

/// A named background pass yields to the soft phase and resumes in the next
/// daemon (size scan, old-tree, catch-up, reconcile, seed refresh, purge).
fn is_pausable(blocker: &Value) -> bool {
    blocker["kind"] == "background_pass"
}

/// Decide from one status whether to go on at all. With the soft phase only a
/// request waiting on a person refuses here; everything else is first asked
/// to pause. Without it a blocker at least [`PRECHECK_LONG`] old refuses. The
/// refusal lists every blocker, not only the long ones.
pub(super) fn precheck(status: &Value, now: SystemTime) -> Result<Precheck, GuiError> {
    let idle = strata_client::drain_idle(status)?;
    let refuses = if strata_client::has_feature(status, strata_client::DRAIN_PREPARE_FEATURE) {
        idle.blockers.iter().any(is_confirming)
    } else {
        idle.blockers.iter().any(|b| is_long(b, now))
    };
    if refuses {
        Ok(Precheck::Busy(idle.blockers))
    } else {
        Ok(Precheck::Ready)
    }
}

/// The verdict during the soft phase, once it has run for [`SOFT_SETTLE`]:
/// the blockers that could not be paused and are long, or `None` to keep
/// waiting. A request waiting on a person always counts.
pub(super) fn unpausable(
    blockers: &[Value],
    now: SystemTime,
    soft: Duration,
) -> Option<Vec<Value>> {
    if soft < SOFT_SETTLE {
        return None;
    }
    let stuck: Vec<Value> = blockers
        .iter()
        .filter(|b| !is_pausable(b) && is_long(b, now))
        .cloned()
        .collect();
    (!stuck.is_empty()).then_some(stuck)
}

fn blockers_detail(reason: &str, blockers: Vec<Value>, extra: Value) -> Value {
    let mut detail = json!({"reason": reason, "blockers": blockers});
    if let (Some(into), Some(from)) = (detail.as_object_mut(), extra.as_object()) {
        into.extend(from.clone());
    }
    detail
}

/// The pre-check refusal. `kind` is `restart` or `move`.
pub(super) fn busy_error(kind: &str, blockers: Vec<Value>) -> GuiError {
    let reason = if kind == "move" {
        "move_daemon_busy"
    } else {
        "daemon_busy"
    };
    GuiError::new(
        Code::Busy,
        "The daemon is busy with work that may take a while. Nothing was changed and writes stay open. Try again when it finishes.",
        blockers_detail(reason, blockers, json!({})),
    )
}

/// The ceiling ran out. The caller releases its lease.
pub(super) fn timeout_error(kind: &str, blockers: Vec<Value>, waited: Duration) -> GuiError {
    let reason = if kind == "move" {
        "move_drain_timeout"
    } else {
        "drain_timeout"
    };
    GuiError::new(
        Code::Busy,
        "The daemon did not become idle in time. No changes were made and writes are open again. Try again when it finishes.",
        blockers_detail(reason, blockers, json!({"waited_s": waited.as_secs()})),
    )
}

/// A legacy daemon sealed `not_idle` while its status looked idle: it is busy
/// with work this version cannot list.
pub(super) fn hidden_work(idle: &DrainIdle, not_idle_seen: u32) -> bool {
    !idle.authoritative && idle.blockers.is_empty() && not_idle_seen > 0
}

/// The blockers a `not_idle` refusal names (`detail.blockers`).
pub(super) fn detail_blockers(error: &GuiError) -> Vec<Value> {
    error.detail["blockers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// The `Draining` progress for one poll. `inflight` and `background` keep the
/// shape the dialog already renders; `blockers` is the full list.
pub(super) fn draining(idle: &DrainIdle, waited: Duration, hidden: bool) -> UpdateState {
    let of = |kinds: &[&str]| {
        idle.blockers
            .iter()
            .filter(|b| kinds.iter().any(|k| b["kind"] == *k))
            .cloned()
            .collect::<Vec<_>>()
    };
    UpdateState::Draining {
        inflight: of(&["request"]),
        background: of(&["repo_lock"]),
        blockers: idle.blockers.clone(),
        // Five-second steps: a poll every second must not be a new event each time.
        waited_s: waited.as_secs() / 5 * 5,
        hidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn status(blockers: Value) -> Value {
        json!({
            "features": ["daemon.seal_check", strata_client::DRAIN_PREPARE_FEATURE],
            "seal_check": {"idle": blockers.as_array().unwrap().is_empty(),
                           "blockers": blockers, "more": 0},
        })
    }

    fn pass(name: &str, start: SystemTime) -> Value {
        json!({"kind": "background_pass", "name": name,
               "started_at": serde_rfc3339::format(&start).unwrap()})
    }

    fn legacy(blockers: Value) -> Value {
        json!({
            "features": ["daemon.seal_check"],
            "seal_check": {"idle": blockers.as_array().unwrap().is_empty(),
                           "blockers": blockers, "more": 0},
        })
    }

    fn request(method: &str, phase: &str, start: SystemTime) -> Value {
        json!({"kind": "request", "method": method, "phase": phase,
               "started_at": serde_rfc3339::format(&start).unwrap()})
    }

    #[test]
    fn a_legacy_daemon_keeps_the_age_precheck() {
        let now = at(1_000);
        let young = legacy(json!([pass("du_scan", at(1_000 - 29))]));
        assert_eq!(precheck(&young, now).unwrap(), Precheck::Ready);
        let old = legacy(json!([
            pass("du_scan", at(1_000 - 30)),
            pass("catch_up", at(999))
        ]));
        let Precheck::Busy(all) = precheck(&old, now).unwrap() else {
            panic!("an old blocker refuses");
        };
        assert_eq!(all.len(), 2, "the refusal lists every blocker");
        assert_eq!(precheck(&legacy(json!([])), now).unwrap(), Precheck::Ready);
    }

    #[test]
    fn a_yielding_scan_of_any_age_does_not_refuse() {
        let now = at(10_000);
        let scan = status(json!([
            pass("du_scan", at(10_000 - 21 * 60)),
            pass("old_tree", at(1))
        ]));
        assert_eq!(precheck(&scan, now).unwrap(), Precheck::Ready);
        let blockers = strata_client::drain_idle(&scan).unwrap().blockers;
        assert_eq!(
            unpausable(&blockers, now, Duration::from_secs(170)),
            None,
            "a pass is waited for, never refused"
        );
    }

    #[test]
    fn a_blocker_that_survives_the_settle_refuses_without_a_lease() {
        let now = at(1_000);
        let publish = request("publish", "running", at(1_000 - 240));
        let young = request("sync", "running", at(1_000 - 5));
        let blockers = vec![pass("du_scan", at(1)), publish.clone(), young];
        // Not judged before the settle.
        assert_eq!(
            unpausable(&blockers, now, SOFT_SETTLE - Duration::from_secs(1)),
            None
        );
        // After it, only the long work that cannot pause is named.
        assert_eq!(unpausable(&blockers, now, SOFT_SETTLE), Some(vec![publish]));
        let lock = json!({"kind": "repo_lock", "repo": "r", "method": "fetch",
            "since": serde_rfc3339::format(&at(1)).unwrap(), "configured": true});
        assert!(unpausable(&[lock], now, SOFT_SETTLE).is_some());
    }

    #[test]
    fn a_confirming_request_refuses_before_prepare() {
        let now = at(1_000);
        let status = status(json!([request("rm", "confirming", at(999))]));
        assert!(matches!(precheck(&status, now).unwrap(), Precheck::Busy(_)));
        let legacy = legacy(json!([request("rm", "confirming", at(999))]));
        assert!(matches!(precheck(&legacy, now).unwrap(), Precheck::Busy(_)));
    }

    #[test]
    fn a_legacy_status_is_checked_with_its_holds_and_queues() {
        let now = at(1_000);
        let since = serde_rfc3339::format(&at(100)).unwrap();
        let status = json!({"inflight": [], "holds": [], "queues": [
            {"session": "s-a", "holder": "gc_trash", "since": since}]});
        assert!(matches!(precheck(&status, now).unwrap(), Precheck::Busy(_)));
        assert!(precheck(&json!({"holds": []}), now).is_err());
    }

    #[test]
    fn errors_carry_blockers_and_the_waited_time() {
        let blockers = vec![pass("du_scan", at(1))];
        let busy = busy_error("move", blockers.clone());
        assert_eq!(busy.reason(), Some("move_daemon_busy"));
        assert_eq!(busy.detail["blockers"].as_array().unwrap().len(), 1);
        assert_eq!(busy_error("restart", vec![]).reason(), Some("daemon_busy"));
        let timeout = timeout_error("restart", blockers, Duration::from_secs(181));
        assert_eq!(timeout.reason(), Some("drain_timeout"));
        assert_eq!(timeout.detail["waited_s"], 181);
        assert_eq!(
            timeout_error("move", vec![], DRAIN_WAIT).reason(),
            Some("move_drain_timeout")
        );
        assert_eq!(timeout.code, Code::Busy.as_str());
    }

    #[test]
    fn hidden_work_needs_a_legacy_daemon_a_clean_status_and_a_not_idle_seal() {
        let legacy = strata_client::drain_idle(&json!({"inflight": [], "holds": []})).unwrap();
        assert!(hidden_work(&legacy, 1));
        assert!(!hidden_work(&legacy, 0));
        let sealed = strata_client::drain_idle(&status(json!([]))).unwrap();
        assert!(
            !hidden_work(&sealed, 3),
            "an authoritative idle is not hidden work"
        );
    }

    #[test]
    fn draining_progress_splits_requests_and_lock_holds_and_keeps_every_blocker() {
        let idle = strata_client::drain_idle(&status(json!([
            {"kind": "request", "method": "gc", "phase": "running"},
            {"kind": "repo_lock", "repo": "r", "method": "fetch", "since": "x", "configured": true},
            pass("du_scan", at(1)),
        ])))
        .unwrap();
        let UpdateState::Draining {
            inflight,
            background,
            blockers,
            waited_s,
            hidden,
        } = draining(&idle, Duration::from_secs(7), false)
        else {
            panic!("draining");
        };
        assert_eq!(
            (inflight.len(), background.len(), blockers.len()),
            (1, 1, 3)
        );
        assert_eq!((waited_s, hidden), (5, false));
    }
}
