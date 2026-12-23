//! Strict plans over `support::Fx`: making one, running one, and what a call
//! left behind.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use strata_overlay::{Base, Overlay, WorkspaceRef, reconcile_full};
use strata_publish::message::Messages;
use strata_publish::pending::{self, Scope};
use strata_publish::strict::{self, Ask, Run};
use strata_publish::{Published, RebaseReport, Result, reconcile_unknown_from_tracking};
use strata_store::PublishPhase;
use strata_types::{
    Action, CommitOid, ConfirmToken, PlanId, PlanLanded, PlanRepo, PublishPlan, PushOutcome,
    ReleaseGroup, RepoName, SessionId, StrataError,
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

/// A run claims its repo of the plan, so the plan has to be in the store.
pub fn record(fx: &Fx, plan: &PublishPlan) {
    if fx.store().publish_plan(&plan.id).unwrap().is_none() {
        fx.store().record_plan(plan).unwrap();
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
        dropped: &BTreeSet::new(),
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
    record(fx, plan);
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

/// Take `session` down, with everything that it has not published.
pub fn remove(fx: &Fx, session: &SessionId) {
    let action = Action::RemoveDiscard {
        session: session.clone(),
        kept_trees: Vec::new(),
    };
    let token = ConfirmToken {
        action,
        issued: Instant::now(),
        nonce: 1,
    };
    fx.sessions().remove(session, true, Some(token)).unwrap();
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

/// What the runs of `repo` left open, settled by what is here.
pub fn recover(fx: &Fx, repo: &str) -> Vec<u64> {
    strict::recover(scope(fx, &fx.rn(repo)))
}

fn scope<'a>(fx: &'a Fx, repo: &'a RepoName) -> Scope<'a> {
    Scope {
        store: fx.store(),
        git: fx.git_of(repo.as_str()),
        repo,
        branch: "main",
    }
}

pub fn settle(fx: &Fx, repo: &str, plan: &PublishPlan) -> Result<()> {
    with_run(fx, repo, plan, &[], scan, |ctx, run| {
        strict::settle(ctx, run.plan)
    })
}

/// What a daemon that starts does about `repo` (daemon.md, step 10): whatever
/// still runs belongs to a dead one, and nobody holds a lock.
pub fn restart(fx: &mut Fx, repo: &str) -> Vec<u64> {
    fx.forget_locks();
    fx.close_store();
    fx.reopen_store();
    fx.reopen_gits();
    for row in fx.store().open_publishes().unwrap() {
        if row.phase == PublishPhase::Running {
            let (from, to) = (PublishPhase::Running, PublishPhase::Unknown);
            let at = SystemTime::now();
            let left = fx
                .store()
                .set_publish_phase(row.group.id, from, to, None, at);
            assert!(left.unwrap());
        }
    }
    let name = fx.rn(repo);
    let closed = reconcile_unknown_from_tracking(fx.store(), fx.git_of(repo), &name, "main");
    pending::reconstruct(scope(fx, &name)).unwrap();
    closed
}

/// How often git ran one of `subs` in `repo` since the last question.
pub fn ran(fx: &Fx, repo: &str, subs: &[&str]) -> usize {
    let calls = fx.git_of(repo).take_git_calls();
    let asked = |arg: &OsString| subs.iter().any(|sub| arg == sub);
    calls.iter().filter(|c| c.args.iter().any(asked)).count()
}

fn hook_file(fx: &Fx, repo: &str) -> PathBuf {
    let origin = fx.sb.root.join(format!("{repo}-origin.git"));
    origin.join("hooks/pre-receive")
}

/// origin runs `body` before it takes a push.
pub fn hook(fx: &Fx, repo: &str, body: &str) {
    let file = hook_file(fx, repo);
    fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
}

pub fn unhook(fx: &Fx, repo: &str) {
    fs::remove_file(hook_file(fx, repo)).unwrap();
}

/// Somebody pushes the chain up to `commit`: `git-strata push`.
pub fn push_chain(fx: &Fx, repo: &str, commit: &CommitOid) {
    let (git, name) = (fx.git_of(repo), fx.rn(repo));
    let dir = fx.sb.root.join(format!("push-{}", random_tag()));
    let staging = dir.join(repo);
    fs::create_dir_all(&dir).unwrap();
    git.export_tree(&git.tree_of(commit).unwrap(), &staging)
        .unwrap();
    git.attach_staging(&staging, &dir.join(format!(".git-{repo}")), commit)
        .unwrap();
    let sent = strata_publish::push(git, &fx.config.repos[&name], &name, &staging, None);
    assert_eq!(sent.unwrap(), PushOutcome::Pushed);
}
