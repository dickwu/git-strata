//! Strict plans over a daemon's handlers: making one, running one, and what it
//! left behind.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};
use strata_daemon::handlers::Server;
use strata_daemon::startup::Core;
use strata_types::{ReleaseGroup, SessionId};

use crate::support::snap::{call, ok};
use crate::support::*;

pub const FILE: &str = "src/index.ts";

/// `FILE` of every repo in `repos`, from a checkpoint taken now.
pub fn request(core: &Core, s: &SessionId, repos: &[&str]) -> ReleaseGroup {
    let batches = repos.iter().map(|repo| {
        let cp = checkpoint(core, s, repo);
        batch(s, repo, cp.id, &[FILE])
    });
    group(batches.collect())
}

pub fn prepare(server: &Server<'_, '_>, core: &Core, s: &SessionId, repos: &[&str]) -> Value {
    let ask = json!({ "group": request(core, s, repos) });
    ok(call(server, "publish_prepare", ask))
}

pub fn publish(server: &Server<'_, '_>, core: &Core, s: &SessionId, repo: &str) -> Value {
    let ask = json!({ "group": request(core, s, &[repo]), "shown": {} });
    call(server, "publish", ask)
}

pub fn execute(server: &Server<'_, '_>, plan: &Value) -> Value {
    let one = json!({ "plan": plan["plan_id"] });
    call(server, "publish_execute", one)
}

pub fn status(server: &Server<'_, '_>, plan: &Value) -> Value {
    let one = json!({ "plan": plan["plan_id"] });
    ok(call(server, "publish_status", one))
}

/// `state` of every repo of a plan, in its order.
pub fn states(server: &Server<'_, '_>, plan: &Value) -> Vec<String> {
    let now = status(server, plan);
    let repos = now["repos"].as_array().unwrap().iter();
    repos
        .map(|r| r["execution"]["state"].as_str().unwrap().to_owned())
        .collect()
}

/// `main` of a repo's origin.
pub fn origin(fx: &Dfx, repo: &str) -> String {
    let dir = fx.sb.path(&format!("{repo}-origin.git"));
    fx.sb.git(&dir, &["rev-parse", "main"])
}

/// Every ref of a main checkout but the tracking refs, and the publish rows of
/// a session there.
pub fn delivered(fx: &Dfx, core: &Core, s: &SessionId, repo: &str) -> (String, usize) {
    let args = ["for-each-ref", "--format=%(refname) %(objectname)"];
    let refs = fx.sb.git(&fx.main(repo), &args);
    let own = refs.lines().filter(|l| !l.contains("/remotes/"));
    let sources = [(s.clone(), repo_name(repo))];
    let rows = core.store.publishes_for_sources(&sources).unwrap();
    (own.collect::<Vec<_>>().join("\n"), rows.len())
}

/// `origin` of `repo` runs `body` before it takes a push.
pub fn on_push(fx: &Dfx, repo: &str, body: &str) {
    let hook = fx.sb.path(&format!("{repo}-origin.git/hooks/pre-receive"));
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

/// `origin` of `repo` refuses every push while `refuse`.
pub fn refuse_pushes(fx: &Dfx, repo: &str, refuse: bool) {
    on_push(fx, repo, &format!("exit {}", u8::from(refuse)));
}

/// `tool` needs a human for every push.
pub fn guarded() -> Dfx {
    let mut fx = Dfx::new();
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.publish.confirm = true;
    fx.write_config();
    fx
}
