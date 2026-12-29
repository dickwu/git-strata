//! An independent, read-only check, including when no config is available.

use std::path::PathBuf;

use serde_json::json;
use strata_daemon::skill::{self, CopyStatus};

use super::probe::Probe;
use super::report::{Check, LIST_MAX};
use super::step::{Step, Target};

pub(super) fn probe(home: PathBuf) -> Probe<()> {
    Probe {
        object: "skill".into(),
        owes: &["sync"],
        at: Target::default(),
        run: Box::new(move |sink| match check(&home) {
            Some(check) => sink.add(check),
            None => sink.gone(),
        }),
    }
}

fn check(home: &std::path::Path) -> Option<Check> {
    let inspect = || Step::InspectSkill.next(&Target::default());
    let Ok(status) = skill::status(home) else {
        return Some(Check::warn("skill", "sync", "skill_state", inspect()));
    };
    let drift: Vec<_> = status
        .locations
        .iter()
        .filter(|l| l.status.drift())
        .collect();
    let check = if status.last_error.is_some() || status.blocked_reason.is_some() {
        Check::warn("skill", "sync", "skill_sync_failed", inspect())
    } else if !drift.is_empty() {
        let next = if drift.iter().any(|l| l.status == CopyStatus::Blocked) {
            inspect()
        } else {
            Step::UpdateSkill.next(&Target::default())
        };
        Check::warn("skill", "sync", "skill_drift", next)
    } else if !status
        .locations
        .iter()
        .any(|l| l.status == CopyStatus::Current)
    {
        return None;
    } else {
        Check::pass("skill", "sync")
    };
    Some(check.with(json!({
        "embedded_version": status.embedded_version,
        "auto_update": status.auto_update,
        "last_error": status.last_error,
        "blocked_reason": status.blocked_reason,
        "count": drift.len(),
        "locations": drift.iter().take(LIST_MAX).collect::<Vec<_>>(),
    })))
}
