//! The catch-up pass moves only sessions that somebody uses. The others stay
//! where they are, `status` and `daemon_status` say so, and the next use of the
//! session has it caught up.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::IN_USE_FOR;
use strata_daemon::handlers::{self, Server, Trackers};
use strata_daemon::startup::{Core, Daemon};
use strata_session::SessionSeam;
use strata_store::{Lifecycle, RebasePending, SESSION_IDLE};
use strata_types::{CommitOid, SessionId, SyncDeps};
use support::close::{self, Shell, call, new_only, ok, publish, publish_as_cli};
use support::*;

const FILE: &str = "src/index.ts";

/// A commit on `repo`'s main, fetched. A session made before is behind it.
fn land(fx: &Dfx, core: &Core, repo: &str, file: (&str, &[u8])) -> CommitOid {
    let main = fx.main(repo);
    let head = fx.sb.commit(&main, &[file], file.0);
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    core.gits[&repo_name(repo)].fetch("origin", "main").unwrap();
    CommitOid::try_from(head).unwrap()
}

fn head(core: &Core, id: &SessionId, repo: &str) -> CommitOid {
    let rec = core.store.session(id).unwrap().unwrap();
    rec.manifest.repos[&repo_name(repo)].head.clone()
}

fn row(core: &Core, id: &SessionId, repo: &str) -> Option<RebasePending> {
    core.store.rebase_pending_of(id, &repo_name(repo)).unwrap()
}

/// One catch-up pass, late enough for every row to be due.
fn pass(d: &Daemon<'_>) {
    let later = SystemTime::now() + Duration::from_secs(3600);
    for (repo, rows) in handlers::catch_up_pass(d, later) {
        for (id, done) in rows.unwrap() {
            assert!(done.is_ok(), "{repo} {id}: {done:?}");
        }
    }
}

fn mark(server: &Server<'_, '_>, id: &SessionId, state: &str) {
    let mark = json!({ "session": id, "state": state, "note": null, "agent": null });
    ok(call(server, "mark", mark));
}

/// `sync --check`, as an agent or the Stop hook sends it: what it says of `tool`.
fn check(server: &Server<'_, '_>, id: &SessionId, hook: bool) -> Value {
    let params = json!({ "session": id, "check": true, "hook": hook, "cwd": null });
    ok(call(server, "sync", params))["upstream"]["repos"]["tool"].clone()
}

fn checkpoint_by_request(server: &Server<'_, '_>, id: &SessionId, repo: &str) {
    let reason = json!({ "kind": "Manual", "message": "so far" });
    let params = json!({ "session": id, "repo": repo, "reason": reason, "paths": [] });
    ok(call(server, "checkpoint", params));
}

/// What an agent's hook sends after the `nth` command in `id`'s `tool`.
fn after_command(server: &Server<'_, '_>, id: &SessionId, nth: u32) {
    let reason = json!({ "kind": "ToolCall", "id": format!("call-{nth}") });
    let params = json!({ "session": id, "repo": "tool", "reason": reason, "paths": [] });
    ok(call(server, "checkpoint", params));
}

/// `id`'s `tool` is left behind: no move was even begun.
#[track_caller]
fn left_behind(core: &Core, id: &SessionId, target: &CommitOid) {
    assert_ne!(&head(core, id, "tool"), target);
    let row = row(core, id, "tool").expect("the session is behind");
    assert_eq!((row.reason.as_str(), row.attempts), (SESSION_IDLE, 0));
    assert_eq!(row.head.as_deref(), Some(target.as_str()));
    let moves = core.store.move_intents(id).unwrap();
    assert!(!moves.iter().any(|m| m.repo == row.repo), "{moves:?}");
}

fn idle_rows(server: &Server<'_, '_>) -> Value {
    ok(call(server, "daemon_status", json!({ "verify": false })))["catch_up"].clone()
}

#[test]
fn a_paused_session_is_left_behind_until_it_is_resumed() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (used, paused) = (
        new_only(&server, &["tool"]),
        new_only(&server, &["front", "tool"]),
    );
    mark(&server, &paused, "done");
    let nobody = json!({ "idle_after_secs": IN_USE_FOR.as_secs(), "idle": [] });
    assert_eq!(idle_rows(&server), nobody);

    let first = land(&fx, &core, "tool", ("up.txt", b"up\n"));
    pass(&d);
    assert_eq!(head(&core, &used, "tool"), first);
    left_behind(&core, &paused, &first);

    // Nobody has to guess why it is behind, or by how much.
    let said = idle_rows(&server)["idle"].clone();
    assert_eq!(said, json!([{ "session": paused, "repos": ["tool"] }]));
    let seen = check(&server, &paused, false);
    assert_eq!(
        (&seen["behind"], &seen["following"]),
        (&json!(1), &json!(true))
    );
    let auto = &seen["auto"];
    let what = (&auto["state"], &auto["reason"], &auto["attempts"]);
    assert_eq!(what, (&json!("waiting"), &json!(SESSION_IDLE), &json!(0)));
    let status = json!({ "cwd": null, "session": paused, "all": false, "chains": false });
    let status = ok(call(&server, "status", status)).to_string();
    let note = "auto-rebase waits until this session is used again";
    assert!(status.contains(note), "{status}");

    // A newer main changes its target and nothing else, and so does the check:
    // an agent asks that of a finished session too.
    let second = land(&fx, &core, "tool", ("more.txt", b"more\n"));
    check(&server, &paused, true);
    pass(&d);
    left_behind(&core, &paused, &second);
    assert_eq!(check(&server, &paused, false)["behind"], 2);

    // Whoever looks right after the use sees a move that is due since then.
    let resumed = SystemTime::now();
    mark(&server, &paused, "active");
    assert_eq!(idle_rows(&server), nobody);
    let due = row(&core, &paused, "tool").unwrap();
    assert_eq!((due.reason.as_str(), due.attempts), ("pending", 0));
    assert!(due.first_at >= resumed, "{due:?}");
    pass(&d);
    assert_eq!(head(&core, &paused, "tool"), second);
    assert_eq!(row(&core, &paused, "tool"), None);
    assert_eq!(idle_rows(&server), nobody);
}

/// What the daemon does for a session that nobody has sent it a request about,
/// and which requests count.
#[test]
fn a_session_is_idle_a_while_after_its_last_request() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let new = || new_only(&server, &["front", "tool"]);
    let (checked, worked, published, looked_at) = (new(), new(), new(), new());
    let all = [&checked, &worked, &published, &looked_at];

    let first = land(&fx, &core, "tool", ("up.txt", b"up\n"));
    core.usage.later(IN_USE_FOR - Duration::from_secs(60));
    pass(&d);
    for id in all {
        assert_eq!(head(&core, id, "tool"), first, "still in use");
    }

    let target = land(&fx, &core, "tool", ("more.txt", b"more\n"));
    core.usage.later(IN_USE_FOR);
    pass(&d);
    let behind = |id: &SessionId| {
        assert_eq!(head(&core, id, "tool"), first);
        row(&core, id, "tool").map(|r| (r.reason, r.attempts))
    };
    let idle = Some((SESSION_IDLE.to_owned(), 0));
    for id in all {
        assert_eq!(behind(id), idle);
    }

    // Any one of these is a use of the session, and one that only looks is not.
    check(&server, &checked, true);
    checkpoint_by_request(&server, &worked, "front");
    fx.sb
        .write(&ws(&core, &published, "front"), FILE, b"mine\n");
    ok(publish(&server, &core, &published, "front", &[FILE]));
    let status = json!({ "cwd": null, "session": looked_at, "all": false, "chains": false });
    ok(call(&server, "status", status));
    pass(&d);
    for id in [&checked, &worked, &published] {
        assert_eq!(head(&core, id, "tool"), target);
        assert_eq!(row(&core, id, "tool"), None);
    }
    assert_eq!(behind(&looked_at), idle);

    // A sync does not wait for a pass.
    let params = json!({ "session": looked_at, "check": false, "cwd": null });
    ok(call(&server, "sync", params));
    assert_eq!(head(&core, &looked_at, "tool"), target);
}

/// A repo that has left the config has no main that a session could be behind.
#[test]
fn a_repo_that_left_the_config_is_not_listed() {
    let mut fx = Dfx::with(&["front", "tool"]);
    let idle = |fx: &Dfx, before: &dyn Fn(&Daemon<'_>, &Server<'_, '_>)| {
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let trackers = Trackers::new(&core);
        let server = Server::new(&d, &trackers);
        before(&d, &server);
        assert_eq!(core.store.rebase_pending(None).unwrap().len(), 1);
        let idle = idle_rows(&server)["idle"].clone();
        drop(server);
        drop(d);
        core.close().unwrap();
        idle
    };
    let listed = idle(&fx, &|d, server| {
        let id = new_only(server, &["front", "tool"]);
        let target = land(&fx, d.core, "tool", ("up.txt", b"up\n"));
        d.core.usage.later(IN_USE_FOR);
        pass(d);
        left_behind(d.core, &id, &target);
    });
    assert_eq!(listed[0]["repos"], json!(["tool"]), "{listed}");

    fx.config.repos.remove(&repo_name("tool"));
    fx.write_config();
    assert_eq!(idle(&fx, &|_, _| ()), json!([]));
}

/// A publish or a sync can take longer than a session stays in use without one.
#[test]
fn a_long_request_counts_until_it_is_over() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["front", "tool"]);
    let target = land(&fx, &core, "tool", ("up.txt", b"up\n"));
    land(&fx, &core, "front", ("up.txt", b"up\n"));
    core.usage.later(IN_USE_FOR);
    pass(&d);
    left_behind(&core, &id, &target);

    let phase = "move.recheck@front".to_string();
    d.sessions.arm(SessionSeam::PauseAt { phase });
    std::thread::scope(|s| {
        let sync = json!({ "session": id, "repos": ["front"] });
        let running = s.spawn(|| call(&server, "sync", sync));
        d.sessions.wait_paused();
        core.usage.later(2 * IN_USE_FOR);
        d.sessions.release();
        ok(running.join().unwrap());
    });
    pass(&d);
    assert_eq!(head(&core, &id, "tool"), target);
}

/// Who marks a session done knows about what still runs in it.
#[test]
fn work_from_before_the_mark_does_not_count() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["front", "tool"]);
    let target = land(&fx, &core, "tool", ("up.txt", b"up\n"));
    land(&fx, &core, "front", ("up.txt", b"up\n"));

    // Nobody has a lock while the base is built.
    let phase = "base.export@front".to_string();
    d.sessions.arm(SessionSeam::PauseAt { phase });
    std::thread::scope(|s| {
        let sync = json!({ "session": id, "repos": ["front"] });
        let running = s.spawn(|| call(&server, "sync", sync));
        d.sessions.wait_paused();
        mark(&server, &id, "done");
        d.sessions.release();
        ok(running.join().unwrap());
    });
    pass(&d);
    left_behind(&core, &id, &target);
}

/// What works in a session is a use of it, whatever comes of it. Nothing else is:
/// the desktop app looks at every session there is, and the cli prepares a publish
/// that nobody may ever make.
#[test]
fn a_session_is_used_by_what_works_in_it() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (id, other) = (new_only(&server, &["tool"]), new_only(&server, &["front"]));
    let target = land(&fx, &core, "tool", ("up.txt", b"up\n"));
    fx.sb.write(&ws(&core, &id, "tool"), FILE, b"mine\n");
    let cp = checkpoint(&core, &id, "tool").id;
    let ask = json!({ "group": group(vec![batch(&id, "tool", cp, &[FILE])]) });
    let plan = ok(call(&server, "publish_prepare", ask.clone()))["plan_id"].clone();

    let of = |mut params: Value| {
        params["session"] = json!(id);
        params
    };
    let in_tool = |mut params: Value| {
        params["repo"] = json!("tool");
        of(params)
    };
    let marked = |state: &str| of(json!({ "state": state, "note": null, "agent": null }));
    let before = json!({ "reason": { "kind": "BeforePublish" }, "paths": [FILE] });
    let saved = json!({ "reason": { "kind": "Manual", "message": "m" }, "paths": [] });
    let looks = [
        ("status", of(json!({ "cwd": null, "all": false }))),
        ("files", in_tool(json!({ "glob": "*" }))),
        ("history_list", of(json!({}))),
        ("snapshot_list", of(json!({}))),
        (
            "merge",
            json!({ "from": other, "into": id, "dry_run": true }),
        ),
        ("checkpoint", in_tool(before)),
        ("publish_plan", ask.clone()),
        ("publish_prepare", ask),
        ("mark", marked("done")),
    ];
    let works = [
        ("mark", marked("active")),
        ("checkpoint", in_tool(saved)),
        (
            "restore",
            in_tool(json!({ "checkpoint": cp, "paths": null })),
        ),
        ("deps_propose", in_tool(json!({ "switch": false }))),
        ("ports_ensure", in_tool(json!({}))),
        ("ports_reassign", in_tool(json!({}))),
        (
            "resolve_move",
            in_tool(json!({ "abandon": true, "accept": false })),
        ),
        ("snapshot_create", of(json!({}))),
        ("merge", json!({ "from": other, "into": id })),
        ("assign", of(json!({ "group": 1, "path": FILE }))),
        ("add", of(json!({ "repos": ["front"] }))),
        ("publish_execute", json!({ "plan": plan })),
    ];
    let looks = looks.map(|(method, params)| (method, params, false));
    let works = works.map(|(method, params)| (method, params, true));
    for ((method, params, used), since) in looks.into_iter().chain(works).zip(1..) {
        core.usage.later(since * IN_USE_FOR);
        pass(&d);
        left_behind(&core, &id, &target);
        let reply = call(&server, method, params);
        let waits = row(&core, &id, "tool").is_some_and(|row| row.reason == SESSION_IDLE);
        assert_eq!(waits, !used, "{method}: {reply}");
    }
}

/// An agent may go on in a session that it marked done. Its hook sends a
/// checkpoint after every command, the one that set the mark too, so only one
/// that finds something new is work.
#[test]
fn work_after_the_mark_counts() {
    let fx = Dfx::with(&["tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let edit = |text: &[u8]| fx.sb.write(&ws(&core, &id, "tool"), FILE, text);
    edit(b"mine\n");
    after_command(&server, &id, 1);
    mark(&server, &id, "done");
    after_command(&server, &id, 2);
    let target = land(&fx, &core, "tool", ("up.txt", b"up\n"));
    pass(&d);
    left_behind(&core, &id, &target);

    edit(b"more\n");
    after_command(&server, &id, 3);
    assert_eq!(idle_rows(&server)["idle"], json!([]));
    pass(&d);
    assert_eq!(head(&core, &id, "tool"), target);
}

/// A push that has to replay the chain moves the sessions whose own commit it
/// replaced: `publish` and `sync` refuse them until then. The user who pushes
/// does not wait for the others, which are only behind.
#[test]
fn a_push_moves_no_session_that_is_only_behind() {
    let mut fx = Dfx::with(&["tool"]);
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().publish.push = false;
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let new = || new_only(&server, &["tool"]);
    let (used, paused, author) = (new(), new(), new());
    mark(&server, &paused, "done");
    fx.sb.write(&ws(&core, &author, "tool"), FILE, b"mine\n");
    ok(publish(&server, &core, &author, "tool", &[FILE]));
    let later = new();
    let replaced = head(&core, &later, "tool");
    strata_daemon::main_sync::reconcile(&core, &tool).unwrap();
    for id in [&used, &paused] {
        let target = row(&core, id, "tool").unwrap().head;
        assert_eq!(target.as_deref(), Some(replaced.as_str()));
    }

    land(&fx, &core, "tool", ("up.txt", b"up\n"));
    let pushed = ok(call(&server, "push", json!({ "repo": "tool" })));
    assert_eq!(pushed["replayed"]["commits"], 1, "{pushed}");
    let copy: CommitOid = serde_json::from_value(pushed["commit"].clone()).unwrap();
    let moved = pushed["rebases"].as_array().unwrap().iter();
    let moved: BTreeSet<_> = moved.map(|m| m["session"].as_str().unwrap()).collect();
    assert_eq!(moved, BTreeSet::from([author.as_str(), later.as_str()]));
    for id in [&author, &later] {
        assert_eq!(head(&core, id, "tool"), copy);
    }
    for id in [&used, &paused] {
        assert!(core.store.move_intents(id).unwrap().is_empty());
    }

    pass(&d);
    assert_eq!(head(&core, &used, "tool"), copy);
    left_behind(&core, &paused, &copy);
}

/// A finished session that is only behind can be waiting for a commit that the
/// push replaces. The push closes it all the same.
#[test]
fn a_push_that_replays_closes_a_finished_session() {
    let mut fx = close::opted_in(&["tool"]);
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().publish.push = false;
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (finished, author) = (new_only(&server, &["tool"]), new_only(&server, &["tool"]));
    mark(&server, &finished, "done");
    fx.sb.write(&ws(&core, &author, "tool"), FILE, b"mine\n");
    ok(publish(&server, &core, &author, "tool", &[FILE]));
    strata_daemon::main_sync::reconcile(&core, &tool).unwrap();
    let target = row(&core, &finished, "tool").unwrap().head;
    let replaced = head(&core, &author, "tool");
    assert_eq!(target.as_deref(), Some(replaced.as_str()));

    land(&fx, &core, "tool", ("up.txt", b"up\n"));
    let pushed = ok(call(&server, "push", json!({ "repo": "tool" })));
    assert_eq!(pushed["replayed"]["commits"], 1, "{pushed}");
    for id in [&finished, &author] {
        assert_eq!(lifecycle(&core, id), Lifecycle::Removed, "{pushed}");
    }
}

/// Edits that main made too are looked for while somebody can hear of them.
#[test]
fn shared_edits_are_not_looked_for_in_a_session_that_nobody_uses() {
    let fx = Dfx::with(&["tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    fx.sb.write(&ws(&core, &id, "tool"), FILE, b"mine\n");
    let target = land(&fx, &core, "tool", (FILE, b"theirs\n"));
    core.usage.later(IN_USE_FOR);
    pass(&d);
    left_behind(&core, &id, &target);
    assert_eq!(check(&server, &id, false)["shared_paths"], Value::Null);
    pass(&d);
    assert_eq!(check(&server, &id, false)["shared_paths"], json!([FILE]));
}

/// A conflict with main is for a person to settle, whoever uses the session
/// meanwhile. It is not tried again, and stays on record.
#[test]
fn a_conflict_stays_on_record() {
    let fx = Dfx::with(&["tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    fx.sb.write(&ws(&core, &id, "tool"), FILE, b"mine\n");
    land(&fx, &core, "tool", (FILE, b"theirs\n"));
    pass(&d);
    let before = row(&core, &id, "tool").unwrap();
    assert_eq!((before.reason.as_str(), before.attempts), ("conflicts", 1));

    core.usage.later(IN_USE_FOR);
    pass(&d);
    assert_eq!(row(&core, &id, "tool"), Some(before));
    assert_eq!(idle_rows(&server)["idle"], json!([]));
}

/// Main gets another set of dependencies. It is installed, and a proposal for
/// it stays open until every session of the repo has followed.
fn new_deps(fx: &Dfx, core: &Core) -> CommitOid {
    let repo = repo_name("tool");
    let head = land(fx, core, "tool", ("bun.lock", b"lock v2\n"));
    strata_daemon::main_sync::reconcile(core, &repo).unwrap();
    strata_daemon::main_sync::deps_auto_pass(core, &repo).unwrap();
    head
}

fn closing(deps: SyncDeps) -> Dfx {
    let mut fx = close::opted_in(&["front", "tool"]);
    fx.config
        .repos
        .get_mut(&repo_name("tool"))
        .unwrap()
        .sync
        .deps = deps;
    fx.write_config();
    fx
}

fn lifecycle(core: &Core, id: &SessionId) -> Lifecycle {
    core.store.session(id).unwrap().unwrap().lifecycle
}

/// Lands `id`'s edit of `front`.
fn deliver(fx: &Dfx, core: &Core, server: &Server<'_, '_>, id: &SessionId, text: &[u8]) -> Value {
    fx.sb.write(&ws(core, id, "front"), FILE, text);
    ok(publish_as_cli(server, id, "front", &[FILE]))
}

/// Nothing moves an idle session to main's new dependencies, so its publish
/// must not wait for that to close it. Where a person decides about the
/// dependencies, it still does.
#[test]
fn a_publish_closes_an_idle_session_whose_other_repo_is_behind() {
    for deps in [SyncDeps::Apply, SyncDeps::Confirm] {
        let fx = closing(deps);
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let trackers = Trackers::new(&core);
        let server = Server::new(&d, &trackers);
        let id = new_only(&server, &["front", "tool"]);
        let target = new_deps(&fx, &core);
        core.usage.later(IN_USE_FOR);
        pass(&d);
        left_behind(&core, &id, &target);

        let out = deliver(&fx, &core, &server, &id, b"mine\n");
        let closed = deps == SyncDeps::Apply;
        assert_eq!(out["closed"], closed, "{deps:?}: {out}");
        if closed {
            assert_eq!(lifecycle(&core, &id), Lifecycle::Removed);
        } else {
            let why = &out["auto_close"]["reasons"];
            assert_eq!(why, &json!(["deps_pending"]), "{out}");
        }
    }
}

/// A session that could not be closed is marked done, but not by anybody who is
/// done with it: it follows main for as long as it is in use. The next publish
/// closes it whether or not it has got there.
#[test]
fn a_finished_session_is_closed_by_a_later_publish() {
    for in_use in [true, false] {
        let fx = closing(SyncDeps::Apply);
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let trackers = Trackers::new(&core);
        let server = Server::new(&d, &trackers);
        let (first, second) = (
            new_only(&server, &["front", "tool"]),
            new_only(&server, &["front"]),
        );
        let target = new_deps(&fx, &core);
        let out = deliver(&fx, &core, &server, &first, b"mine\n");
        let why = &out["auto_close"]["reasons"];
        assert_eq!(why, &json!(["deps_pending"]), "{out}");
        if in_use {
            pass(&d);
            assert_eq!(head(&core, &first, "tool"), target);
        } else {
            core.usage.later(IN_USE_FOR);
            pass(&d);
            left_behind(&core, &first, &target);
        }
        closes(&fx, &core, &server, &second, &first);
    }
}

/// `second` publishes to `front`, and that closes `first` too.
#[track_caller]
fn closes(fx: &Dfx, core: &Core, server: &Server<'_, '_>, second: &SessionId, first: &SessionId) {
    fx.sb
        .write(&ws(core, second, "front"), "other.txt", b"other\n");
    let out = ok(publish(server, core, second, "front", &["other.txt"]));
    assert_eq!(out["closed"], true, "{out}");
    assert_eq!(lifecycle(core, first), Lifecycle::Removed, "{out}");
}

/// The dependencies that a session lands itself stay a proposal until its
/// siblings have them, and one of those may never be used again. In `apply`
/// mode nobody has to decide, so that is no reason to keep the session.
#[test]
fn a_session_that_landed_new_dependencies_is_closed() {
    for (deps, held) in [
        (SyncDeps::Apply, false),
        (SyncDeps::Apply, true),
        (SyncDeps::Confirm, false),
    ] {
        let fx = closing(deps);
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let trackers = Trackers::new(&core);
        let server = Server::new(&d, &trackers);
        let (paused, own, other) = (
            new_only(&server, &["tool"]),
            new_only(&server, &["front", "tool"]),
            new_only(&server, &["front"]),
        );
        mark(&server, &paused, "done");
        let root = ws(&core, &own, "tool");
        fx.sb.write(&root, "package.json", NEW_DEP.as_bytes());
        let propose = json!({ "session": own, "repo": "tool", "switch": false });
        ok(call(&server, "deps_propose", propose));

        // Its own move comes later if something stands in the workspace.
        let shell = held.then(|| Shell::standing_in(&root));
        let out = ok(publish(&server, &core, &own, "tool", &["package.json"]));
        drop(shell);
        let what = format!("{deps:?}, held {held}: {out}");
        let done = deps == SyncDeps::Apply && !held;
        assert_eq!(out["closed"], done, "{what}");
        if deps == SyncDeps::Confirm {
            let why = &out["auto_close"]["reasons"];
            assert_eq!(why, &json!(["deps_pending"]), "{what}");
            continue;
        }
        pass(&d);
        let open = core.store.proposals(Some(&repo_name("tool")), true);
        let open: Vec<_> = open.unwrap().into_iter().map(|p| p.origin).collect();
        assert_eq!(open, [Some(own.clone())], "{what}");
        let target = serde_json::from_value(out["published"][0]["commit"].clone());
        left_behind(&core, &paused, &target.unwrap());
        if held {
            closes(&fx, &core, &server, &other, &own);
        }
        assert_eq!(lifecycle(&core, &own), Lifecycle::Removed, "{what}");
    }
}

/// A publish whose push was refused is pushed whenever somebody does it. The
/// rest of it, the session's own move, does not wait for the session to be used
/// again: without that move the session could not be closed.
#[test]
fn a_session_whose_push_was_made_later_is_closed() {
    let fx = closing(SyncDeps::Apply);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let new = || new_only(&server, &["front"]);
    let (first, second) = (new(), new());
    let hook = fx.sb.path("front-origin.git/hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fx.sb.write(&ws(&core, &first, "front"), FILE, b"mine\n");
    let refused = publish(&server, &core, &first, "front", &[FILE]);
    assert_eq!(refused["ok"], false, "{refused}");
    mark(&server, &first, "done");
    core.usage.later(IN_USE_FOR);
    pass(&d);
    let waits = row(&core, &first, "front").unwrap();
    assert_eq!(waits.reason, "publish_unfinished");

    // The close has to see the base of what was pushed, and nobody built it.
    fs::remove_file(&hook).unwrap();
    let pushed = ok(call(&server, "push", json!({ "repo": "front" })));
    assert_eq!(lifecycle(&core, &first), Lifecycle::Active, "{pushed}");
    pass(&d);
    let landed = serde_json::from_value(pushed["commit"].clone()).unwrap();
    assert_eq!(head(&core, &first, "front"), landed);
    closes(&fx, &core, &server, &second, &first);
}

/// An agent settles a conflict with main by taking its edit back, and publishes
/// something else before the pass has tried again.
#[test]
fn a_session_whose_conflict_was_settled_is_closed() {
    let fx = closing(SyncDeps::Apply);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (first, second) = (
        new_only(&server, &["front", "tool"]),
        new_only(&server, &["front"]),
    );
    let root = ws(&core, &first, "tool");
    let before = fs::read(root.join(FILE)).unwrap();
    fx.sb.write(&root, FILE, b"mine\n");
    let target = land(&fx, &core, "tool", (FILE, b"theirs\n"));
    pass(&d);
    assert_eq!(row(&core, &first, "tool").unwrap().reason, "conflicts");

    fx.sb.write(&root, FILE, &before);
    let out = deliver(&fx, &core, &server, &first, b"mine\n");
    let why = &out["auto_close"]["reasons"];
    assert_eq!(why, &json!(["conflicts"]), "{out}");
    pass(&d);
    assert_eq!(head(&core, &first, "tool"), target);
    closes(&fx, &core, &server, &second, &first);
}
