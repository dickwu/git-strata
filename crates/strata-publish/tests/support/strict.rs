//! Strict plans over `support::Fx`: making one, running one, and what a call
//! left behind.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::Value;
use strata_overlay::{Base, Overlay, WorkspaceRef, reconcile_full};
use strata_publish::message::Messages;
use strata_publish::strict::{self, Ask, Run};
use strata_publish::{Published, RebaseReport, Result};
use strata_types::{
    CommitOid, ConfirmToken, PlanId, PlanLanded, PlanRepo, PublishPlan, ReleaseGroup, RepoName,
    SessionId, StrataError,
};

use crate::support::*;

/// What a session's workspace of `repo` holds now, read from the disk.
pub fn scan(fx: &Fx, session: &SessionId, repo: &RepoName) -> Result<Overlay> {
    let name = repo.as_str();
    let base = fx.base_of(session, name);
    let manifest = fx.store().manifest(repo, &base.tree)?;
    let base = Base {
        dir: fx.store().base_dir(&base),
        r#gen: base,
        manifest: Arc::new(manifest.expect("base manifest")),
    };
    let workspace = WorkspaceRef {
        session,
        repo,
        root: &fx.ws(session, name),
        config: &fx.config.repos[repo],
        git: fx.git_of(name),
        store: fx.store(),
    };
    reconcile_full(&workspace, &base)
}

/// [`scan`] for a call that has to hold the session's queue place.
fn scan_held(fx: &Fx, session: &SessionId, repo: &RepoName) -> Result<Overlay> {
    let held = fx.queues.held_now();
    assert!(held.contains(&session.to_string()), "{session}: {held:?}");
    scan(fx, session, repo)
}

pub fn plan_id() -> PlanId {
    PlanId::try_from("plan-abcdefgh".to_owned()).unwrap()
}

pub fn prepare_with(
    fx: &Fx,
    repo: &str,
    group: &ReleaseGroup,
    messages: &Messages,
) -> Result<PlanRepo> {
    let deps = fx.deps_ctx(repo);
    let sessions = fx.sessions();
    let ask = Ask {
        id: &plan_id(),
        group,
        landed: &[],
        messages,
        scan: &|session, repo| scan_held(fx, session, repo),
    };
    strict::prepare(&fx.ctx(&deps, &sessions), &ask)
}

pub fn prepare(fx: &Fx, repo: &str, group: &ReleaseGroup) -> Result<PlanRepo> {
    prepare_with(fx, repo, group, &Messages::default())
}

/// A plan of `repos` that may run for an hour.
pub fn plan(repos: Vec<PlanRepo>, landed: Vec<PlanLanded>) -> PublishPlan {
    let created = SystemTime::now();
    PublishPlan {
        id: plan_id(),
        created,
        expires: created + Duration::from_secs(3600),
        repos,
        landed,
    }
}

/// `f` with the run of `plan` in `repo` after the repos in `done`.
fn with_run<T>(
    fx: &Fx,
    repo: &str,
    plan: &PublishPlan,
    done: &[&str],
    scan: impl Fn(&Fx, &SessionId, &RepoName) -> Result<Overlay>,
    f: impl FnOnce(&strata_publish::Ctx, &Run) -> Result<T>,
) -> Result<T> {
    let deps = fx.deps_ctx(repo);
    let sessions = fx.sessions();
    let done: BTreeSet<RepoName> = done.iter().map(|r| repo_name(r)).collect();
    let run = Run {
        plan,
        done: &done,
        scan: &|session, repo| scan(fx, session, repo),
    };
    f(&fx.ctx(&deps, &sessions), &run)
}

pub fn verify(fx: &Fx, repo: &str, plan: &PublishPlan, done: &[&str]) -> Result<()> {
    with_run(fx, repo, plan, done, scan_held, strict::verify)
}

pub fn inspect(fx: &Fx, repo: &str, plan: &PublishPlan, done: &[&str]) -> Vec<StrataError> {
    let found = with_run(fx, repo, plan, done, scan, |ctx, run| {
        Ok(strict::inspect(ctx, run))
    });
    found.unwrap()
}

pub fn publish_confirmed(
    fx: &Fx,
    repo: &str,
    plan: &PublishPlan,
    done: &[&str],
    confirm: Option<ConfirmToken>,
) -> Result<Published> {
    with_run(fx, repo, plan, done, scan_held, |ctx, run| {
        strict::publish(ctx, run, confirm, None)
    })
}

pub fn publish(fx: &Fx, repo: &str, plan: &PublishPlan, done: &[&str]) -> Result<Published> {
    publish_confirmed(fx, repo, plan, done, None)
}

/// A session that edits `path` in `repo`, its checkpoint, and that selector.
pub fn edited(fx: &Fx, repo: &str, path: &str, content: &[u8]) -> (SessionId, ReleaseGroup) {
    let session = fx.new_session(&[repo]);
    fx.edit(&session, repo, &[(path, content)]);
    let cp = fx.checkpoint(&session, repo);
    let batch = batch(&session, repo, cp.id, &[path]);
    (session, group(vec![batch]))
}

/// Move `session`'s workspace of `repo` onto origin's tip, as the daemon does
/// with an idle one.
pub fn follow_main(fx: &Fx, repo: &str, session: &SessionId) {
    let deps = fx.deps_ctx(repo);
    let sessions = fx.sessions();
    let repo = repo_name(repo);
    let head = CommitOid::try_from(fx.origin_head(repo.as_str(), "main")).unwrap();
    let base = sessions.ensure_base(&repo, &head).unwrap();
    let ctx = fx.ctx(&deps, &sessions);
    let auto = strata_publish::MovePolicy::Auto;
    let session = session.clone();
    let moved = strata_publish::rebase_session_with(&ctx, session, &repo, base, head, auto);
    let moved = moved.unwrap();
    assert!(matches!(moved, RebaseReport::Moved { .. }), "{moved:?}");
}

pub fn commit_tree(fx: &Fx, repo: &str, rev: &str) -> String {
    fx.sb.tree_of(&fx.main(repo), rev)
}

/// Everything a refused or a mere planning call must leave as it was.
#[derive(Debug, PartialEq, Eq)]
pub struct Delivered {
    commits: Vec<Value>,
    chain: Option<String>,
    origin: String,
    layouts: Vec<String>,
    tmp: Vec<String>,
}

fn names(dir: std::path::PathBuf) -> Vec<String> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let names = entries.map(|e| e.file_name().to_string_lossy().into_owned());
    names.collect()
}

pub fn delivered(fx: &Fx, repo: &str) -> Delivered {
    let rows = fx.store().publishes().unwrap().into_iter();
    let outcomes = rows.filter_map(|r| r.outcome);
    let layouts = fx.store().sessions().unwrap().into_iter();
    let layouts = layouts.flat_map(|s| names(s.manifest.root));
    Delivered {
        commits: outcomes
            .map(|o| o["commit"].clone())
            .filter(|c| !c.is_null())
            .collect(),
        chain: fx.read_ref(repo, "refs/strata/publish/main"),
        origin: fx.origin_head(repo, "main"),
        layouts: layouts
            .filter(|n| n.starts_with(".strata-publish-"))
            .collect(),
        tmp: names(fx.root().join("store/tmp")),
    }
}

/// `detail.why` of a plan that is refused for good.
pub fn why(e: &StrataError) -> &str {
    detail_str(e, "why").unwrap_or_default()
}

pub fn paths(e: &StrataError) -> Vec<String> {
    let detail = e.detail.as_ref().expect("a detail");
    let paths = detail["paths"].as_array().expect("detail.paths");
    let paths = paths.iter().map(|p| p.as_str().unwrap().to_owned());
    paths.collect()
}
