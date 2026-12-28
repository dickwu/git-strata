//! A combined check uses one version per sibling. Never choose an arbitrary
//! winner if two contributing sessions pinned different generations.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use strata_types::{Code, PlanRepo, PlanSibling, PublishPlan, RepoName, SessionId, StrataError};

use crate::siblings::{self, Prepared};
use crate::{Ctx, Result};

/// Resolve only the names left over after the candidate trees are known.
/// This runs outside the publish locks, just like ordinary sibling preparation.
pub(super) fn pin(ctx: &Ctx, plan: &mut PublishPlan) -> Result<()> {
    let mut needs = BTreeMap::new();
    let mut names = BTreeSet::new();
    for part in &plan.repos {
        let (cfg, _) = ctx.sessions.repo_handles(&part.repo)?;
        cfg.validate_commands()?;
        if cfg.checks.is_empty() && cfg.group_checks.is_empty() {
            continue;
        }
        for name in &cfg.check_siblings {
            if plan.repo(name).is_none() {
                names.insert(name.clone());
                needs
                    .entry(part.repo.clone())
                    .or_insert_with(Vec::new)
                    .push(name);
            }
        }
    }
    let mut pins: BTreeMap<RepoName, PlanSibling> = BTreeMap::new();
    let sources: BTreeSet<_> = plan
        .repos
        .iter()
        .flat_map(|r| r.batches.iter().map(|b| &b.session))
        .collect();
    for id in &sources {
        let Some(rec) = ctx.store.session(id)? else {
            return Err(StrataError::new(
                Code::NoSuchSession,
                format!("no session {id}"),
            ));
        };
        for name in &names {
            let Some(ws) = rec.manifest.repos.get(name) else {
                continue;
            };
            if let Some(other) = pins.get(name) {
                if other.base != ws.base {
                    let message = format!(
                        "the sessions have different pins for check sibling {name}. Align their bases before validating"
                    );
                    return Err(StrataError::new(Code::Drift, message).with_detail(json!({
                        "reason": "group_sibling_conflict", "repo": name,
                        "pins": [other, {"repo": name, "session": id, "base": ws.base}],
                    })));
                }
                continue;
            }
            pins.insert(
                name.clone(),
                PlanSibling {
                    repo: name.clone(),
                    session: Some((*id).clone()),
                    base: ws.base.clone(),
                },
            );
        }
    }
    let missing = names.iter().filter(|n| !pins.contains_key(*n));
    let prep = siblings::fill(ctx, missing)?;
    if let Some(first) = prep.missing.first() {
        let owner = needs
            .iter()
            .find(|(_, names)| names.contains(&&first.repo))
            .map_or(ctx.repo, |(name, _)| name);
        let session = plan
            .repo(owner)
            .and_then(|p| p.batches.iter().map(|b| &b.session).min());
        return Err(siblings::missing_error(owner, session, &prep.missing));
    }
    for (repo, base) in prep.ready {
        pins.insert(
            repo.clone(),
            PlanSibling {
                repo,
                session: None,
                base,
            },
        );
    }
    for part in &mut plan.repos {
        let needed = needs.get(&part.repo).into_iter().flatten();
        part.siblings = needed.map(|name| pins[*name].clone()).collect();
    }
    Ok(())
}

/// D21 refreshes just the main-tip fills. Participants have their own gates.
pub(crate) fn supplied(ctx: &Ctx, part: &PlanRepo, layout: &SessionId) -> Result<Prepared> {
    let names = part
        .siblings
        .iter()
        .filter(|s| s.session.is_none())
        .map(|s| &s.repo);
    let prep = siblings::fill(ctx, names)?;
    if !prep.missing.is_empty() {
        return Err(siblings::missing_error(
            ctx.repo,
            Some(layout),
            &prep.missing,
        ));
    }
    Ok(prep)
}

/// A pin can belong to another participant's session. Look it up at its
/// original source, including on status and under the final publish lock.
pub(crate) fn versions(ctx: &Ctx, part: &PlanRepo, prep: &Prepared) -> Result<Vec<PlanSibling>> {
    let mut now = Vec::new();
    for pin in &part.siblings {
        let base = match &pin.session {
            None => prep.ready.get(&pin.repo).cloned(),
            Some(s) => ctx
                .store
                .session(s)?
                .and_then(|rec| rec.manifest.repos.get(&pin.repo).map(|w| w.base.clone())),
        };
        if let Some(base) = base {
            now.push(PlanSibling {
                base,
                ..pin.clone()
            });
        }
    }
    Ok(now)
}

pub(super) fn read_only(plan: &PublishPlan) -> BTreeMap<&RepoName, &PlanSibling> {
    plan.repos
        .iter()
        .flat_map(|part| part.siblings.iter().map(|pin| (&pin.repo, pin)))
        .collect()
}
