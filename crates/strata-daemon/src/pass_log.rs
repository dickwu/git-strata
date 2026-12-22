//! One dated line on stderr for every gc and archive pass, whether it did
//! something, nothing, or failed. git-stratad installs no `tracing` subscriber,
//! so an event would be lost; launchd keeps stderr in `daemon.err.log`.

use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use strata_store::GcReport;
use strata_types::{RepoName, StrataError};

use crate::startup::Core;
use crate::{GC_KEEP, Result};

/// `Store::gc_repo` under the write lock of `repo`.
pub(crate) fn gc_repo(core: &Core, repo: &RepoName) -> Result<GcReport> {
    let pass = format!("gc {repo}");
    // The time in the line is the gc's own, without the wait for the lock.
    let ran = core.locks.with_repo(repo, || {
        Ok(logged(core, &pass, || core.store.gc_repo(repo, GC_KEEP)))
    });
    ran.unwrap_or_else(|no_lock| logged(core, &pass, || Err(no_lock)))
}

/// Run `f`, then print its line.
pub(crate) fn logged<T: Serialize>(
    core: &Core,
    pass: &str,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let begun = Instant::now();
    let result = f();
    let outcome = match &result {
        Ok(report) => counts(&serde_json::to_value(report).unwrap_or_default()),
        Err(e) => failure(e),
    };
    let secs = begun.elapsed().as_secs_f64();
    core.warnings
        .log(&format!("{pass}: {outcome} ({secs:.1} s)"));
    result
}

/// `Busy (gc_running): another gc is running`.
pub(crate) fn failure(e: &StrataError) -> String {
    let reason = e.detail.as_ref().and_then(|d| d["reason"].as_str());
    let reason = reason.map_or(String::new(), |r| format!(" ({r})"));
    format!("{:?}{reason}: {}", e.code, e.message)
}

/// The counts in `report` that are not zero, as `base_gens=2 dirs_retired=3`.
fn counts(report: &Value) -> String {
    let fields = report.as_object().into_iter().flatten();
    let said: Vec<String> = fields
        .filter(|(name, _)| *name != "keep_secs")
        .filter_map(|(name, value)| {
            let n = match value {
                Value::Number(n) => n.as_u64()?,
                Value::Array(items) => items.len() as u64,
                Value::Bool(yes) => u64::from(*yes),
                _ => return None,
            };
            (n > 0).then(|| format!("{name}={n}"))
        })
        .collect();
    if said.is_empty() {
        "nothing to do".to_owned()
    } else {
        said.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use strata_types::Code;

    use super::*;

    #[test]
    fn a_line_has_the_counts_that_are_not_zero() {
        let report = json!({
            "scope": "tool", "started": "2026-01-01T00:00:00Z", "keep_secs": 1_209_600,
            "base_gens": 2, "deps_sets": 0, "stuck": ["a", "b"], "corrupt": [], "vacuumed": true,
        });
        assert_eq!(counts(&report), "base_gens=2 stuck=2 vacuumed=1");
        assert_eq!(
            counts(&json!({ "keep_secs": 5, "base_gens": 0 })),
            "nothing to do"
        );
    }

    #[test]
    fn a_failure_has_its_code_and_reason() {
        let e = StrataError::new(Code::Busy, "another gc is running");
        assert_eq!(failure(&e), "Busy: another gc is running");
        let e = e.with_detail(json!({ "reason": "gc_running" }));
        assert_eq!(failure(&e), "Busy (gc_running): another gc is running");
    }
}
