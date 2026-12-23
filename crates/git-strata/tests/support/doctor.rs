//! Reading a `doctor` reply, running the steps it names, and the states it
//! has to find.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::startup::{Core, DaemonBefore, InstanceLock};
use strata_session::{SessionSeam, Sessions};
use strata_store::PublishPhase;
use strata_types::{
    Batch, CheckpointId, CommitOid, ProposalId, ReleaseGroup, RepoName, RepoPath, SessionId,
};

use super::live::{Live, write};
use super::{BIN, FakeDaemon, Home, Run, git};

/// The step for what only a start of the daemon settles, while one runs.
pub const RESTART: &str = "git-strata daemon stop && git-strata daemon start";

/// `package.json` of a `Live` deps repo with one more dependency.
pub const NEW_DEP: &str =
    "{\n  \"name\": \"tool\",\n  \"dependencies\": { \"x\": \"^1.0.0\", \"y\": \"^2.0.0\" }\n}\n";

pub fn find<'a>(data: &'a Value, id: &str) -> Option<&'a Value> {
    data["checks"].as_array().unwrap().iter().find(|c| {
        let (object, check) = (c["object"].as_str(), c["check"].as_str());
        format!("{}/{}", object.unwrap(), check.unwrap()) == id
    })
}

/// The check `id` (`<object>/<check>`) of a reply.
#[track_caller]
pub fn check<'a>(data: &'a Value, id: &str) -> &'a Value {
    find(data, id).unwrap_or_else(|| panic!("no check {id} in {data:#}"))
}

#[track_caller]
pub fn assert_check(data: &Value, id: &str, status: &str, reason: &str) {
    let c = check(data, id);
    let found = (c["status"].as_str(), c["reason"].as_str());
    assert_eq!(found, (Some(status), Some(reason)), "{c:#}");
}

#[track_caller]
pub fn assert_status(data: &Value, id: &str, status: &str) {
    let c = check(data, id);
    assert_eq!(c["status"], status, "{c:#}");
}

#[track_caller]
pub fn assert_blocked(data: &Value, id: &str, by: &str) {
    assert_check(data, id, "unchecked", "blocked");
    assert_eq!(check(data, id)["blocked_by"], by);
}

/// The step of the check `id` is a human's that no command does.
#[track_caller]
pub fn assert_no_command(data: &Value, id: &str) {
    let c = check(data, id);
    let next = (&c["next"]["by"], &c["next"]["run"]);
    assert_eq!(next, (&json!("human"), &Value::Null), "{c:#}");
}

/// The step of the check `id` is `run`, and `by`'s.
#[track_caller]
pub fn assert_step(data: &Value, id: &str, by: &str, run: &str) {
    let c = check(data, id);
    let next = (c["next"]["by"].as_str(), c["next"]["run"].as_str());
    assert_eq!(next, (Some(by), Some(run)), "{c:#}");
}

/// Run a step's command as given: in a shell, without a terminal.
#[track_caller]
pub fn run_step(home: &Home, check: &Value) -> Run {
    let run = check["next"]["run"].as_str().expect("a command");
    let bin = Path::new(BIN).parent().unwrap();
    let mut shell = Command::new("/bin/sh");
    for (k, v) in home.cmd(&[]).get_envs() {
        match v {
            Some(v) => shell.env(k, v),
            None => shell.env_remove(k),
        };
    }
    let out = shell
        .args(["-c", run])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run::from(out).with_args(&[run])
}

#[track_caller]
fn works_for(by: &str, home: &Home, data: &Value, id: &str) {
    let c = check(data, id);
    assert_eq!(c["next"]["by"], by, "{c:#}");
    run_step(home, c).ok();
}

/// A step any agent may run.
#[track_caller]
pub fn agent_step(home: &Home, data: &Value, id: &str) {
    works_for("agent", home, data, id);
}

/// A step of the agent that works in the session it names.
#[track_caller]
pub fn session_step(home: &Home, data: &Value, id: &str) {
    works_for("session_agent", home, data, id);
}

/// A human's step stops without a terminal and does nothing.
#[track_caller]
pub fn human_step(home: &Home, data: &Value, id: &str) {
    let c = check(data, id);
    assert_eq!(c["next"]["by"], "human", "{c:#}");
    assert_eq!(run_step(home, c).err_code(), "NotTty", "{c:#}");
}

pub fn rn(s: &str) -> RepoName {
    RepoName::try_from(s.to_string()).unwrap()
}

pub fn path(s: &str) -> RepoPath {
    RepoPath::try_from(s.to_string()).unwrap()
}

/// Longer than anything normal takes.
pub fn long_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(3 * 3600)
}

/// `text` at the end of config.toml.
pub fn add_to_config(lv: &Live, text: &str) {
    let file = lv.home.config_dir().join("config.toml");
    let config = fs::read_to_string(&file).unwrap();
    fs::write(file, format!("{config}{text}")).unwrap();
}

/// A commit on main that origin has and the daemon fetched. (The push alone
/// moves none of the refs strata reads.)
pub fn advance_main(lv: &Live, core: &Core, repo: &str, rel: &str, content: &[u8]) {
    let main = lv.main(repo);
    write(&main, rel, content);
    git(&main, lv.home.path(), &["add", "--", rel]);
    git(&main, lv.home.path(), &["commit", "-qm", "advance"]);
    git(&main, lv.home.path(), &["push", "-q", "origin", "main"]);
    core.gits[&rn(repo)].fetch("origin", "main").unwrap();
}

/// The proposal the daemon makes when the install inputs of `tool` change.
pub fn propose_main(lv: &Live, core: &Core) -> ProposalId {
    advance_main(lv, core, "tool", "package.json", NEW_DEP.as_bytes());
    let (repo, main) = (rn("tool"), lv.main("tool"));
    let git_of = &core.gits[&repo];
    let head = git(&main, lv.home.path(), &["rev-parse", "HEAD"]);
    let head = CommitOid::try_from(head).unwrap();
    let ctx = strata_deps::Ctx {
        store: &core.store,
        paths: &core.config.paths,
        repo: &repo,
        cfg: &core.config.repos[&repo],
        git: git_of,
        env: &core.env,
        locks: &core.locks,
    };
    let tree = git_of.tree_of(&head).unwrap();
    let p = strata_deps::observe_main(&ctx, &tree, &head, &main).unwrap();
    p.expect("new install inputs").id
}

/// A row that says `a.txt` of the session's first checkpoint is being
/// published to `tool`; nobody does.
pub fn open_publish(core: &Core, session: &SessionId) -> u64 {
    let batch = Batch {
        session: session.clone(),
        repo: rn("tool"),
        checkpoint: CheckpointId::from(1),
        paths: vec![path("a.txt")],
    };
    let group = ReleaseGroup {
        id: 0,
        batches: vec![batch],
    };
    core.store.record_publish(&group, long_ago()).unwrap()
}

/// The same row once a start of the daemon found it, with the commit the
/// publish had written; its check.
pub fn unknown_publish(core: &Core, session: &SessionId, commit: Option<&str>) -> String {
    let id = open_publish(core, session);
    let (from, to) = (PublishPhase::Running, PublishPhase::Unknown);
    let outcome = commit.map(|c| json!({ "repo": "tool", "commit": c }));
    let at = SystemTime::now();
    let set = core
        .store
        .set_publish_phase(id, from, to, outcome.as_ref(), at);
    assert!(set.unwrap());
    format!("publish:{id}/finished")
}

/// The top of `tool`'s publish chain.
pub fn published(lv: &Live) -> String {
    let top = ["rev-parse", "refs/strata/publish/main"];
    git(&lv.main("tool"), lv.home.path(), &top)
}

/// Sessions whose next work stops where `phase` begins, as if the daemon had
/// ended there.
pub fn stopping<'a>(core: &'a Core, phase: &str) -> Sessions<'a> {
    let (config, gits, env) = (&core.config, &core.gits, &core.env);
    let sessions = Sessions::open(config, gits, &core.store, &core.locks, env, &DaemonBefore);
    let sessions = sessions.unwrap();
    sessions.arm(SessionSeam::StopAt {
        phase: phase.into(),
    });
    sessions
}

/// Move the session's `tool` to main, as far as `phase`.
pub fn stop_move(core: &Core, session: &SessionId, phase: &str) {
    let repo = rn("tool");
    let git_of = &core.gits[&repo];
    let rec = core.store.session(session).unwrap().unwrap();
    let deps = &rec.manifest.repos[&repo].base.deps;
    let main = strata_deps::main_tip(&core.config.repos[&repo], git_of);
    let main = main.unwrap().expect("a fetched main");
    let sessions = stopping(core, &format!("move.{phase}"));
    let tree = git_of.tree_of(&main).unwrap();
    let base = sessions.ensure_base_for(&repo, &tree, deps).unwrap();
    let stopped = core.locks.with_repo(&repo, || {
        sessions.move_workspace(session, &git_of.repo_id(), base, main)
    });
    let detail = stopped.unwrap_err().detail.expect("the seam's");
    assert_eq!(detail["phase"], format!("move.{phase}"));
}

/// Put a store of schema v5 in place of the one under `root`.
pub fn put_old_store(root: &Path) {
    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../strata-store/tests/fixtures/store-v5.db"
    );
    let store = root.join("store");
    for side in ["store.db-wal", "store.db-shm", "store.db-tshm"] {
        let _ = fs::remove_file(store.join(side));
    }
    fs::copy(FIXTURE, store.join("store.db")).unwrap();
}

/// The lock a running daemon holds.
pub fn hold_lock(home: &Home) -> InstanceLock {
    await_unlocked(home);
    InstanceLock::take(&strata_daemon::lock_path(&home.config_dir())).unwrap()
}

/// Wait until the lock of a daemon that ended is free. A child that some
/// other test is starting holds a copy of it until its exec.
pub fn await_unlocked(home: &Home) {
    let lock = strata_daemon::lock_path(&home.config_dir());
    let started = Instant::now();
    while strata_daemon::startup::instance_running(&lock).unwrap() {
        assert!(started.elapsed() < Duration::from_secs(20), "still held");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The socket path, without what a daemon that ended left there.
fn free_socket(home: &Home) -> PathBuf {
    let socket = home.socket();
    let _ = fs::remove_file(&socket);
    socket
}

/// A daemon that answers `daemon_status` with `extra` over a current reply.
pub fn fake(home: &Home, extra: Value) -> FakeDaemon {
    fake_in_turn(home, move |_| Some(extra.clone()))
}

/// The same, where `extra` gets how many requests came before; for `None` the
/// daemon hangs up without an answer.
pub fn fake_in_turn(
    home: &Home,
    extra: impl Fn(usize) -> Option<Value> + Send + 'static,
) -> FakeDaemon {
    let asked = AtomicUsize::new(0);
    FakeDaemon::start(&free_socket(home), move |q| {
        let Some(extra) = extra(asked.fetch_add(1, Ordering::SeqCst)) else {
            return Value::Null;
        };
        let mut data = json!({
            "features": strata_daemon::FEATURES, "store_schema": strata_types::STORE_SCHEMA,
            "warnings": [], "activity": [], "inflight": [], "draining": null,
        });
        for (k, v) in extra.as_object().unwrap() {
            data[k] = v.clone();
        }
        json!({ "id": q["id"], "ok": true, "data": data })
    })
}

/// A daemon that refuses every request with `code` and `detail`.
pub fn refusing(home: &Home, code: &'static str, detail: Value) -> FakeDaemon {
    FakeDaemon::start(&free_socket(home), move |q| {
        let error = json!({ "code": code, "message": "refused", "detail": detail });
        json!({ "id": q["id"], "ok": false, "error": error })
    })
}
