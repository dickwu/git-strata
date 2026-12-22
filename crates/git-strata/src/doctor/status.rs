//! What a status reply of the daemon says about it: whether this CLI and it
//! understand each other, whether it takes writes, which config it works
//! from, and what it warns about.

use std::time::SystemTime;

use serde_json::{Value, json};
use strata_types::{STORE_SCHEMA, serde_rfc3339};

use super::daemon::OBJECT;
use super::report::{Check, LIST_MAX, check_id, first_line};
use super::step::{Step, Target};
use super::store;
use crate::ctx::Ctx;

pub(super) const VERSION: &str = "version";
pub(super) const CAPABILITIES: &str = "capabilities";
const ACCEPTING: &str = "accepting";
const CONFIG: &str = "config";
const WARNINGS: &str = "warnings";
/// The checks that need the reply.
pub(super) const CHECKS: [&str; 5] = [VERSION, CAPABILITIES, ACCEPTING, CONFIG, WARNINGS];

pub(super) fn checks(ctx: &Ctx, status: &Value) -> [Check; CHECKS.len()] {
    [
        version(status),
        capabilities(status),
        accepting(status),
        config(ctx, status),
        warnings(status),
    ]
}

fn version(status: &Value) -> Check {
    let next = |step: Step| step.next(&Target::default());
    let cli = env!("CARGO_PKG_VERSION");
    let shown = json!({ "cli": cli, "daemon": status["version"] });
    let daemon = status["version"]
        .as_str()
        .and_then(strata_types::release_version);
    match strata_types::release_version(cli).zip(daemon) {
        Some((cli, daemon)) if cli > daemon => {
            Check::warn(OBJECT, VERSION, "daemon_older", next(Step::RestartDaemon))
        }
        Some((cli, daemon)) if cli < daemon => {
            Check::warn(OBJECT, VERSION, "cli_older", next(Step::UpdateCli))
        }
        Some(_) => Check::pass(OBJECT, VERSION),
        // A build that is no release. They do understand each other: the
        // daemon took the request, and this CLI its answer.
        None => Check::pass(OBJECT, VERSION).because("not_compared"),
    }
    .with(shown)
}

/// The features this CLI knows and the daemon does not announce, and whether
/// both write the same store schema.
fn capabilities(status: &Value) -> Check {
    let has: Vec<&str> = strings(&status["features"]);
    let missing: Vec<&str> = strata_daemon::FEATURES
        .iter()
        .copied()
        .filter(|f| !has.contains(f))
        .collect();
    let schema = status["store_schema"].as_u64();
    let shown = json!({
        "missing": missing.iter().take(LIST_MAX).collect::<Vec<_>>(),
        "missing_count": missing.len(),
        "store_schema": { "cli": STORE_SCHEMA, "daemon": schema },
    });
    let warn = |reason: &str, step: Step| {
        Check::warn(OBJECT, CAPABILITIES, reason, step.next(&Target::default()))
    };
    let check = match schema {
        Some(s) if s > u64::from(STORE_SCHEMA) => warn("cli_older", Step::UpdateCli),
        Some(s) if s < u64::from(STORE_SCHEMA) => warn("store_schema_older", Step::RestartDaemon),
        _ if !missing.is_empty() => warn("features_missing", Step::RestartDaemon),
        _ => Check::pass(OBJECT, CAPABILITIES),
    };
    check.with(shown)
}

/// Whether the daemon takes writes now.
fn accepting(status: &Value) -> Check {
    let draining = &status["draining"];
    if draining.is_null() {
        return Check::pass(OBJECT, ACCEPTING);
    }
    let (reason, step) = if draining["sealed"] == true {
        ("sealed", Step::OpenApp)
    } else {
        ("draining", Step::DaemonStatus)
    };
    Check::warn(OBJECT, ACCEPTING, reason, step.next(&Target::default()))
        .with(json!({ "then": draining["then"], "expires_at": draining["expires_at"] }))
}

/// Whether the daemon works from the config.toml on disk.
fn config(ctx: &Ctx, status: &Value) -> Check {
    let warn = |reason: &str, step: Step| {
        Check::warn(OBJECT, CONFIG, reason, step.next(&Target::default()))
    };
    let loaded = &status["config"];
    let fields = strings(&loaded["restart_required"]);
    let loaded_at = serde_json::from_value::<SystemTime>(loaded["loaded_at"].clone());
    let loaded_at = loaded_at.ok().and_then(|t| serde_rfc3339::format(&t).ok());
    let shown = json!({ "loaded_at": loaded_at });
    if !fields.is_empty() {
        return warn("restart_required", Step::RestartDaemon)
            .with(shown)
            .with(json!({ "fields": fields }));
    }
    let on_disk = std::fs::read(&ctx.paths.config_file)
        .ok()
        .and_then(|bytes| strata_daemon::reload::source_hash(&bytes).ok());
    match (on_disk, loaded["hash"].as_str()) {
        (Some(disk), Some(hash)) if disk != hash => warn("not_applied", Step::ReloadConfig),
        (None, _) => Check::blocked(OBJECT, CONFIG, &check_id(store::CONFIG, store::READABLE)),
        _ => Check::pass(OBJECT, CONFIG),
    }
    .with(shown)
}

/// The daemon's own warnings, by kind and what they name; their free text
/// stays in `daemon status`. Without `UnknownPublish`: each open publish has a
/// check of its own, which knows whether anybody has to act.
fn warnings(status: &Value) -> Check {
    const NAMES: [&str; 4] = ["repo", "session", "id", "reason"];
    // A warning is `"Kind"` or `{"Kind": {fields}}`.
    let mut rows: Vec<Value> = status["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| match w {
            Value::String(kind) => Some(json!({ "kind": kind })),
            Value::Object(m) => m.iter().next().map(|(kind, fields)| {
                let mut row = json!({ "kind": kind });
                for name in NAMES {
                    if let Some(v) = fields.get(name).filter(|v| !v.is_null()) {
                        row[name] = v.clone();
                    }
                }
                row
            }),
            _ => None,
        })
        .filter(|row| row["kind"] != "UnknownPublish")
        .collect();
    // Not among the warnings, and `daemon status` does not print it.
    if let Some(error) = status["sessions_audit_error"].as_str() {
        rows.push(json!({ "kind": "SessionsAuditError", "error": first_line(error) }));
    }
    if rows.is_empty() {
        return Check::pass(OBJECT, WARNINGS);
    }
    let broken = |r: &Value| {
        ["StorePoisoned", "VerifyFailed", "UnknownPush"]
            .iter()
            .any(|k| r["kind"] == *k)
    };
    let next = Step::DaemonStatus.next(&Target::default());
    let check = if rows.iter().any(broken) {
        Check::fail(OBJECT, WARNINGS, "daemon_warns", next)
    } else {
        Check::warn(OBJECT, WARNINGS, "daemon_warns", next)
    };
    let count = rows.len();
    check.with(json!({
        "warnings": rows.into_iter().take(LIST_MAX).collect::<Vec<_>>(), "count": count,
    }))
}

pub(super) fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::report::Status;
    use super::*;

    fn status() -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "features": strata_daemon::FEATURES,
            "store_schema": STORE_SCHEMA,
            "draining": null,
            "warnings": [],
        })
    }

    #[test]
    fn versions_and_capabilities_name_the_side_that_is_behind() {
        let same = status();
        assert_eq!(version(&same).status, Status::Pass);
        assert_eq!(capabilities(&same).status, Status::Pass);

        for (daemon, reason) in [("0.3.3", "daemon_older"), ("99.0.0", "cli_older")] {
            let mut v = status();
            v["version"] = json!(daemon);
            let c = version(&v);
            assert_eq!((c.status, c.reason.as_str()), (Status::Warn, reason));
            assert_eq!(c.evidence["daemon"], daemon);
        }
        // A pass says when nothing was compared.
        let mut v = status();
        v["version"] = json!("built from source");
        let c = version(&v);
        assert_eq!(
            (c.status, c.reason.as_str()),
            (Status::Pass, "not_compared")
        );
        let mut v = status();
        v["features"] = json!(["sync"]);
        let c = capabilities(&v);
        assert_eq!(c.reason, "features_missing");
        assert_eq!(
            c.evidence["missing_count"],
            strata_daemon::FEATURES.len() - 1
        );
        assert_eq!(c.evidence["missing"].as_array().unwrap().len(), LIST_MAX);
        // The schema says more than the features it explains.
        for (schema, reason) in [
            (STORE_SCHEMA - 1, "store_schema_older"),
            (STORE_SCHEMA + 1, "cli_older"),
        ] {
            v["store_schema"] = json!(schema);
            assert_eq!(capabilities(&v).reason, reason);
        }
    }

    #[test]
    fn a_draining_or_warning_daemon_is_no_pass() {
        let mut v = status();
        assert_eq!(accepting(&v).status, Status::Pass);
        v["draining"] =
            json!({ "sealed": false, "then": null, "expires_at": "2026-01-01T00:00:00Z" });
        assert_eq!(accepting(&v).reason, "draining");
        v["draining"]["sealed"] = json!(true);
        assert_eq!(accepting(&v).reason, "sealed");

        v["warnings"] = json!([{ "LongHold": {
            "repo": "tool", "method": "publish", "session": null, "origin": "request" } }]);
        let c = warnings(&v);
        assert_eq!(c.status, Status::Warn);
        assert_eq!(
            c.evidence["warnings"],
            json!([{ "kind": "LongHold", "repo": "tool" }])
        );
        // The text of a warning may quote anything; only `daemon status` prints it.
        v["warnings"] = json!(["StorePoisoned", { "VerifyFailed": { "message": "private" } }]);
        let c = warnings(&v);
        assert_eq!(c.status, Status::Fail);
        assert_eq!(c.evidence["count"], 2);
        assert!(!format!("{:?}", c.evidence).contains("private"));

        v["warnings"] = json!([]);
        assert_eq!(warnings(&v).status, Status::Pass);
        v["sessions_audit_error"] = json!("disk full\nprivate");
        let c = warnings(&v);
        assert_eq!(c.status, Status::Warn);
        assert_eq!(c.evidence["warnings"][0]["error"], "disk full");
    }
}
