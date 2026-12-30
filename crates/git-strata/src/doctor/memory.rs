//! Local health checks. The existing daemon/capabilities check covers
//! memory.read.v1. No diagnostic asks the daemon for a memory resolution.

use std::sync::Arc;

use strata_daemon::memory::vault;
use strata_store::{Lifecycle, SessionRecord};
use strata_types::StrataError;

use super::probe::Probe;
use super::repo::Repos;
use super::report::{Check, Status};
use super::step::{Step, Target};
use super::store::{self, Base, Shared};
use crate::ctx::Ctx;

const OBJECT: &str = "memory";
const ROOT: &str = "root";
const EDITION: &str = "memory";

pub(super) fn blocked(by: &str) -> Check {
    Check::blocked(OBJECT, ROOT, by)
}

/// Keep fixed reasons only. Neither an OS diagnostic nor a private identifier
/// belongs in a report, even when the caller requests all checks.
fn finding(object: &str, check: &'static str, e: &StrataError) -> Check {
    let next = Step::InspectMemory.next(&Target::default());
    match e.detail.as_ref().and_then(|d| d["reason"].as_str()) {
        Some(reason @ ("memory_manifest" | "memory_identity" | "memory_read_limit")) => {
            Check::fail(object, check, reason, next)
        }
        Some(reason @ ("memory_root" | "memory_schema" | "memory_changed" | "memory_backlog")) => {
            Check::warn(object, check, reason, next)
        }
        _ => Check::fail(object, check, "memory_io", next),
    }
}

/// A stopped daemon is normal for an offline check. A running daemon with
/// pending edits cannot authorize a different root or checkout.
pub(super) fn root(
    ctx: &Ctx,
    base: &Arc<Base>,
    daemon_checks: &[Check],
    at: &Target,
    store_open: bool,
) -> Probe<bool> {
    let by = if !base.daemon.known() {
        Some(base.daemon.blocker())
    } else if base.daemon.up() {
        daemon_checks
            .iter()
            .find(|c| c.name == "config" && c.status != Status::Pass)
            .map(Check::id)
    } else {
        None
    };
    let base = base.clone();
    let paths = ctx.paths.clone();
    Probe {
        object: OBJECT.into(),
        owes: &[ROOT],
        at: at.clone(),
        run: Box::new(move |sink| {
            let check = if let Some(by) = by {
                blocked(&by)
            } else if paths.config().as_ref() != Ok(&base.config) {
                Check::warn(
                    OBJECT,
                    ROOT,
                    "memory_changed",
                    Step::InspectMemory.next(&Target::default()),
                )
            } else if !store_open && base.config.paths.root.symlink_metadata().is_err() {
                blocked(&store::open_id())
            } else {
                match vault::inspect_root(&base.config) {
                    Ok(()) => Check::pass(OBJECT, ROOT),
                    Err(e) => finding(OBJECT, ROOT, &e),
                }
            };
            let usable = check.status == Status::Pass || check.reason == "memory_backlog";
            sink.add(check);
            usable
        }),
    }
}

/// Doctor normally includes build siblings. Only the memory check narrows
/// to tracked members, even for the intersection of --session and --repo.
pub(super) fn probes(
    base: &Arc<Base>,
    repos: &Repos,
    at: &Target,
    root_ok: bool,
    selected: Option<(&Arc<Shared>, &SessionRecord)>,
) -> Vec<Probe<()>> {
    let mut out = Vec::new();
    for (name, repo) in repos {
        let guard = if at.selector.is_some() {
            let Some((shared, rec)) = selected else {
                continue;
            };
            if rec.lifecycle != Lifecycle::Active
                || !rec.manifest.repos.get(name).is_some_and(|ws| ws.tracked)
            {
                continue;
            }
            Some((shared.clone(), rec.manifest.id.clone(), rec.created))
        } else if at.repo.as_ref() == Some(name) {
            None
        } else {
            continue;
        };
        let object = format!("repo:{name}");
        let base = base.clone();
        let name = name.clone();
        let by = repo.as_ref().err().cloned();
        out.push(Probe {
            object: object.clone(),
            owes: &[EDITION],
            at: Target {
                repo: Some(name.clone()),
                ..at.clone()
            },
            run: Box::new(move |sink| {
                if !root_ok {
                    return sink.add(Check::blocked(&object, EDITION, "memory/root"));
                }
                if let Some(by) = by {
                    return sink.add(Check::blocked(&object, EDITION, &by));
                }
                // A disappearing member no longer owes a check. A failed
                // store read does, and must never make the report healthy.
                let in_scope = || {
                    let Some((shared, session, created)) = &guard else {
                        return true;
                    };
                    match shared.store.session(session) {
                        Ok(Some(rec))
                            if rec.lifecycle == Lifecycle::Active
                                && rec.created == *created
                                && rec.manifest.repos.get(&name).is_some_and(|ws| ws.tracked) =>
                        {
                            return true;
                        }
                        Ok(_) => sink.gone(),
                        Err(_) => sink.add(Check::fail(
                            &object,
                            EDITION,
                            "memory_io",
                            Step::InspectMemory.next(&Target::default()),
                        )),
                    }
                    false
                };
                if !in_scope() {
                    return;
                }
                let check = match vault::inspect_local(&base.config, &name, None) {
                    Err(e) => finding(&object, EDITION, &e),
                    Ok(s) if s.cleanup => Check::warn(
                        &object,
                        EDITION,
                        "memory_cleanup",
                        Step::InspectMemory.next(&Target::default()),
                    ),
                    Ok(s) if s.edition.is_none() => Check::pass(&object, EDITION).because("empty"),
                    Ok(_) => Check::pass(&object, EDITION),
                };
                if in_scope() {
                    sink.add(check);
                }
            }),
        });
    }
    out
}
