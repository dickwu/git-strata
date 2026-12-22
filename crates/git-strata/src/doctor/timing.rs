//! Where the daemon's recent work spent its time (`daemon_status.stages`).

use serde_json::{Value, json};

use super::daemon::{OBJECT, call_status};
use super::probe::Clock;
use super::report::{check_id, reason_of};
use super::status::{CAPABILITIES, strings};
use super::store::Scope;
use crate::ctx::Ctx;
use crate::rpc::CallError;

const FEATURE: &str = "daemon_status.stages";
/// Slow operations shown by default.
const SLOWEST: usize = 3;

pub(super) enum Timing {
    /// The daemon's whole record.
    Known(Value),
    /// `data.timing`, which says why there is none.
    Missing(Value),
}

impl Timing {
    pub(super) fn blocked(by: &str) -> Timing {
        Timing::Missing(json!({ "available": false, "blocked_by": by }))
    }

    pub(super) fn ask(ctx: &Ctx, clock: &Clock, status: &Value) -> Timing {
        if !strings(&status["features"]).contains(&FEATURE) {
            return Timing::blocked(&check_id(OBJECT, CAPABILITIES));
        }
        let params = json!({ "verify": false, "stages": true });
        Timing::Missing(match call_status(ctx, clock, params) {
            Ok(v) if v["stages"].is_object() => return Timing::Known(v["stages"].clone()),
            Ok(_) => json!({ "available": false, "error": "not_reported" }),
            Err(CallError::Timeout { waited, .. }) => json!({
                "available": false, "timeout_ms": waited.as_millis() as u64,
            }),
            Err(e) => json!({ "available": false, "error": reason_of(&e.into_error()) }),
        })
    }

    /// `data.timing`: with `full` the daemon's whole record, else the slowest
    /// recent operations and the stage each spent most of its time in. Only
    /// operations of `scope` are listed; the record's counts are of all.
    pub(super) fn json(&self, scope: &Scope, full: bool) -> Value {
        let stages = match self {
            Timing::Known(stages) => stages,
            Timing::Missing(why) => return why.clone(),
        };
        let slow = stages["slow"].as_array().into_iter().flatten();
        let slow = slow.filter(|op| scope.operation(op));
        if full {
            let slow: Vec<&Value> = slow.collect();
            let mut all = stages.clone();
            all["slow"] = json!(slow);
            all["available"] = json!(true);
            return all;
        }
        json!({
            "available": true, "window_s": stages["window_s"], "truncated": stages["truncated"],
            "slowest": slow.take(SLOWEST).map(brief).collect::<Vec<_>>(),
        })
    }
}

/// One slow operation in a line: what, how long, and its longest stage.
fn brief(op: &Value) -> Value {
    let longest = op["stages"]
        .as_object()
        .into_iter()
        .flatten()
        .max_by_key(|(_, t)| t["total_ms"].as_u64())
        .map(|(stage, t)| json!({ "stage": stage, "total_ms": t["total_ms"] }));
    json!({
        "method": op["method"], "session": op["session"], "repo": op["repo"],
        "elapsed_ms": op["elapsed_ms"], "longest": longest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use strata_types::RepoName;

    #[test]
    fn a_scope_lists_only_the_operations_that_name_it() {
        let op = |session: Value, repo: Value| json!({ "session": session, "repo": repo });
        let (a, b) = (json!("s-aaaaaaaa"), json!("s-bbbbbbbb"));
        let (tool, web, none) = (json!("tool"), json!("web"), Value::Null);
        let ops = [
            op(a.clone(), tool.clone()),
            op(a.clone(), none.clone()),
            op(b, tool.clone()),
            op(none.clone(), tool.clone()),
            op(none.clone(), none),
            op(a, web),
        ];
        let timing = Timing::Known(json!({ "operations": 9, "window_s": 600, "slow": ops }));
        let listed = |session: Option<&str>, repos: Option<&[&str]>| {
            let repo = |r: &&str| RepoName::try_from(r.to_string()).unwrap();
            let scope = Scope {
                session: session.map(str::to_owned),
                repos: repos.map(|r| r.iter().map(repo).collect()),
            };
            let full = timing.json(&scope, true);
            assert_eq!(full["operations"], 9, "the counts are of all");
            let slow = full["slow"].as_array().unwrap();
            let slowest = timing.json(&scope, false)["slowest"].clone();
            let shown = slowest.as_array().unwrap().len();
            assert_eq!(shown, slow.len().min(SLOWEST));
            let at = |op: &Value| ops.iter().position(|o| o == op).unwrap();
            slow.iter().map(at).collect::<Vec<_>>()
        };
        let s = Some("s-aaaaaaaa");
        assert_eq!(listed(None, None), [0, 1, 2, 3, 4, 5]);
        assert_eq!(listed(s, Some(&["tool", "web"])), [0, 1, 5]);
        assert_eq!(listed(s, Some(&["tool"])), [0, 1]);
        assert_eq!(listed(None, Some(&["tool"])), [0, 2, 3]);
        assert_eq!(
            listed(Some("T-1"), None),
            [0; 0],
            "a ticket nobody could look up"
        );
    }

    #[test]
    fn the_short_form_says_when_it_does_not_cover_the_window() {
        let timing = |truncated: bool| {
            let v =
                json!({ "operations": 900, "window_s": 600, "slow": [], "truncated": truncated });
            Timing::Known(v).json(&Scope::default(), false)
        };
        let shown = json!({ "available": true, "window_s": 600, "truncated": true, "slowest": [] });
        assert_eq!(timing(true), shown, "and no count since the daemon's start");
        assert_eq!(timing(false)["truncated"], false);
    }

    #[test]
    fn a_slow_operation_is_cut_to_its_longest_stage() {
        let v = brief(&json!({
            "method": "sync", "session": "s-aaaaaaaa", "repo": null, "elapsed_ms": 900,
            "stages": { "scan": { "count": 1, "total_ms": 200 }, "git_op": { "count": 9, "total_ms": 600 } },
        }));
        assert_eq!(v["longest"], json!({ "stage": "git_op", "total_ms": 600 }));
        assert_eq!(
            brief(&json!({ "method": "rm", "stages": {} }))["longest"],
            Value::Null
        );
    }
}
