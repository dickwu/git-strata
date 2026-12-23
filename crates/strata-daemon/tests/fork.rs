//! Forks through the daemon (daemon.md, "Forks"). What a fork holds is tested
//! in strata-session and what keeps its base in strata-publish; here it is the
//! reply, the requests a fork is refused, and what the daemon does by itself.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_confirm::seams::Verdict;
use strata_daemon::handlers::Server;
use strata_daemon::startup::{Core, Daemon};
use strata_session::SessionSeam;
use strata_store::{Lifecycle, ReplayPlan};
use strata_types::SessionId;
use support::snap::*;
use support::*;

fn id_of(made: &Value) -> SessionId {
    serde_json::from_value(made["manifest"]["id"].clone()).unwrap()
}

/// A fork of `parent` as it is now.
fn fork(server: &Server<'_, '_>, parent: &SessionId) -> SessionId {
    let snap = create(server, parent);
    id_of(&ok(call(server, "fork", one(&snap))))
}

fn status(server: &Server<'_, '_>, id: &SessionId) -> Value {
    let ask = json!({ "session": id, "cwd": null, "all": false });
    ok(call(server, "status", ask))["sessions"][0]["status"].clone()
}

fn check(server: &Server<'_, '_>, id: &SessionId) -> Value {
    let ask = json!({ "session": id, "check": true });
    ok(call(server, "sync", ask))["upstream"]["repos"]["tool"].clone()
}

#[test]
fn the_reply_says_what_the_fork_starts_from() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        write(&core, &parent, "tool", "not published\n");
        let snap = create(server, &parent);
        let ask = json!({ "snapshot": snap["id"], "ticket": "try-a", "agent": "codex" });
        let made = ok(call(server, "fork", ask));
        let id = id_of(&made);

        assert_eq!(made["warnings"], json!([]));
        let manifest = &made["manifest"];
        assert_eq!(
            (&manifest["ticket"], &manifest["agent"]),
            (&json!("try-a"), &json!("codex"))
        );
        let fork = &made["fork"];
        assert_eq!(
            (&fork["session"], &fork["parent"], &fork["snapshot"]),
            (&json!(id), &json!(parent), &snap["id"])
        );
        assert_eq!(fork["state"], "ready");
        for repo in ["tool", "front"] {
            let (got, from) = (&fork["repos"][repo], &snap["repos"][repo]);
            assert_eq!(
                (&got["tracked"], &got["head"], &got["base"]),
                (&from["tracked"], &from["head"], &from["base"]),
                "{repo}"
            );
            assert_eq!(got["parent_checkpoint"], from["checkpoint"], "{repo}");
            assert_eq!(got["ref"], json!(format!("refs/strata/pins/{id}")));
        }
        let text = fs::read_to_string(ws(&core, &id, "tool").join("src/index.ts"));
        assert_eq!(text.unwrap(), "not published\n");

        assert_eq!(status(server, &parent)["forks"], json!([id]));
        let origin = json!({ "session": parent, "snapshot": snap["id"] });
        assert_eq!(status(server, &id)["forked_from"], origin);
        assert!(status(server, &id).get("forks").is_none());

        let ports = |s: &SessionId| {
            let ask = json!({ "session": s, "repo": "tool" });
            ok(call(server, "ports_ensure", ask))["ports"].clone()
        };
        assert_ne!(ports(&id), ports(&parent), "a lease of its own");
    });
}

/// The snapshot already said what it leaves out. The fork is where it is
/// missing, so its reply says so again, and adds what has changed since.
#[test]
fn warnings_name_what_the_fork_does_not_have() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        write(&core, &parent, "front", "in an untracked sibling\n");
        let snapped = ok(call(
            server,
            "snapshot_create",
            json!({ "session": parent }),
        ));
        assert_eq!(snapped["warnings"].as_array().unwrap().len(), 1);
        let made = ok(call(server, "fork", one(&snapped["snapshot"])));
        assert_eq!(made["warnings"], snapped["warnings"]);

        fx.sb.set_bun_version("9.9.9");
        let made = ok(call(server, "fork", one(&snapped["snapshot"])));
        let drifted = |repo: &str| {
            let all = made["warnings"].as_array().unwrap().iter();
            let mut all = all.filter(|w| w["repo"] == repo && w["kind"] == "deps_drift");
            all.next().unwrap()["drift"].clone()
        };
        for repo in ["tool", "front"] {
            assert_eq!(drifted(repo), json!(["toolchain"]), "{made:#}");
        }
    });
}

/// Main of `repo` gets a commit that writes the file `path`.
fn main_moves(fx: &Dfx, repo: &str, path: &str) {
    let main = fx.main(repo);
    fx.sb.commit(&main, &[(path, b"new\n")], "next");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
}

/// What the session published waits to be the base of its workspace.
fn replay_is_due(core: &Core, id: &SessionId) {
    let repo = repo_name("tool");
    let at = core.store.session(id).unwrap().unwrap();
    let at = &at.manifest.repos[&repo];
    let plan = ReplayPlan {
        session: id.clone(),
        planned_head: at.head.to_string(),
        planned_tree: at.base.tree.to_string(),
    };
    let (head, now) = (plan.planned_head.clone(), SystemTime::now());
    core.store.plan_replay(&repo, &[plan], now).unwrap();
    let adopted = core.store.settle_planned(id, &repo, &head, true, now);
    assert!(adopted.unwrap());
}

/// A fork that can only be compared is made all the same, and its reply says
/// why nothing of it comes back.
#[test]
fn the_reply_says_what_keeps_a_fork_from_being_merged() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let warned = |snap: &Value| {
            let made = ok(call(server, "fork", one(snap)));
            let all = made["warnings"].as_array().unwrap().iter();
            let all = all.map(|w| (w["kind"].clone(), w["repos"].clone()));
            all.collect::<Vec<_>>()
        };
        let parent = session(server);
        let snap = create(server, &parent);
        assert_eq!(warned(&snap), []);
        main_moves(&fx, "tool", "up.txt");
        ok(call(server, "sync", json!({ "session": parent })));
        assert_eq!(warned(&snap), [(json!("parent_moved"), json!(["tool"]))]);
        let ask = json!({ "session": parent, "discard": false });
        ok(call(server, "rm", ask));
        assert_eq!(warned(&snap), [(json!("parent_closed"), json!([]))]);

        let parent = session(server);
        let snap = create(server, &parent);
        replay_is_due(&core, &parent);
        assert_eq!(warned(&snap), [(json!("parent_leaving"), json!(["tool"]))]);
    });
}

/// A sync that somebody asks for goes through, whatever was forked from the
/// session. It says which forks cannot be merged after it.
#[test]
fn a_sync_names_the_forks_that_it_leaves_behind() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        write(&core, &parent, "tool", "not published\n");
        let id = fork(server, &parent);
        let sync = || ok(call(server, "sync", json!({ "session": parent })));
        assert_eq!(sync().get("forks_left"), None, "it stayed where it is");

        main_moves(&fx, "tool", "up.txt");
        let moved = sync();
        assert_eq!(moved["repos"]["tool"]["result"], "moved", "{moved:#}");
        assert_eq!(moved["forks_left"], json!([id]));
        let next = moved["next"].as_str().unwrap();
        assert!(next.ends_with("it has left the base they share"), "{next}");
        assert!(next.contains(id.as_str()), "{next}");
        let no = call(server, "merge", json!({ "from": id, "into": parent }));
        assert_eq!(refused(&no), ("HeadMoved", "parent_moved"));

        main_moves(&fx, "tool", "more.txt");
        assert_eq!(sync().get("forks_left"), None, "said once");
    });
}

/// It says so too when it moved one repo and failed in the next.
#[test]
fn a_sync_that_stops_halfway_names_them_as_well() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let ask = json!({ "ticket": null, "repos": ["front", "tool"], "only": true });
        let parent = id_of(&ok(call(server, "new", ask))["session"]);
        write(&core, &parent, "tool", "not published\n");
        let id = fork(server, &parent);
        main_moves(&fx, "front", "up.txt");
        main_moves(&fx, "tool", "src/index.ts");
        let no = call(server, "sync", json!({ "session": parent }));
        assert_eq!(refused(&no).0, "Conflict", "{no:#}");
        let detail = &no["error"]["detail"];
        assert_eq!(detail["done"]["front"]["result"], "moved", "{no:#}");
        assert_eq!(detail["forks_left"], json!([id]));
    });
}

#[test]
fn a_fork_is_not_published_synced_or_extended() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let ask = json!({ "ticket": null, "repos": ["tool"], "only": true });
        let made = ok(call(server, "new", ask))["session"].clone();
        let parent = id_of(&made);
        write(&core, &parent, "tool", "not published\n");
        let id = fork(server, &parent);
        fs::write(ws(&core, &id, "tool").join("mine.txt"), "mine\n").unwrap();
        let cp = checkpoint(&core, &id, "tool").id;
        let batches = group(vec![batch(&id, "tool", cp, &["mine.txt"])]);
        let refs = fx.sb.git(&fx.main("tool"), &["for-each-ref"]);

        let asks = [
            ("publish", json!({ "group": batches, "shown": {} })),
            ("publish_plan", json!({ "group": batches })),
            ("publish_prepare", json!({ "group": batches })),
            ("sync", json!({ "session": id })),
            ("add", json!({ "session": id, "repos": ["front"] })),
            (
                "assign",
                json!({ "group": 1, "path": "mine.txt", "session": id }),
            ),
        ];
        for (method, ask) in asks {
            let no = call(server, method, ask);
            assert_eq!(refused(&no), ("InvalidInput", "fork_candidate"), "{method}");
            let detail = &no["error"]["detail"];
            assert_eq!(
                (&detail["session"], &detail["parent"]),
                (&json!(id), &json!(parent)),
                "{method}"
            );
        }
        assert_eq!(
            fx.sb.git(&fx.main("tool"), &["for-each-ref"]),
            refs,
            "nothing was committed or moved"
        );

        // What a session does with its own files works.
        let ask = json!({ "session": id, "repo": "tool", "paths": [], "reason": { "kind": "Manual", "message": "mine" } });
        ok(call(server, "checkpoint", ask));
        let start = core.store.fork_of(&id).unwrap().unwrap();
        let start = start.repos[&repo_name("tool")].checkpoint.unwrap();
        ok(call(
            server,
            "restore",
            json!({ "session": id, "checkpoint": start, "repo": "tool", "paths": null }),
        ));
        assert!(!ws(&core, &id, "tool").join("mine.txt").exists());
    });
}

/// `following` is what an agent and its Stop hook go by, so neither side is
/// told to sync while siblings are being compared.
#[test]
fn neither_side_is_told_to_sync_while_there_is_a_fork() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let free = check(server, &parent);
        assert_eq!(free["following"], true);
        assert!(free.get("held_by_forks").is_none(), "{free}");
        let id = fork(server, &parent);
        support::close::advance(&fx, &core, "tool", "newer");
        for (s, held) in [(&parent, Some(&json!(true))), (&id, None)] {
            let seen = check(server, s);
            assert_eq!(
                (&seen["following"], &seen["behind"], seen.get("fix")),
                (&json!(false), &json!(1), None),
                "{s}: {seen}"
            );
            assert_eq!(seen.get("held_by_forks"), held, "{s}: {seen}");
        }
        ok(call(
            server,
            "rm",
            json!({ "session": id, "discard": false }),
        ));
        let seen = check(server, &parent);
        assert_eq!(seen["following"], true);
        assert!(seen["fix"].is_string(), "{seen}");
    });
}

/// What a session published itself still moves it. If that is stuck, its agent
/// needs the command, fork or not.
#[test]
fn a_parent_is_told_to_sync_when_its_own_move_is_stuck() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let id = fork(server, &parent);
        replay_is_due(&core, &parent);

        let seen = check(server, &parent);
        assert_eq!(
            (&seen["following"], &seen["held_by_forks"]),
            (&json!(false), &json!(true))
        );
        let command = format!("cd ~ && git-strata sync --session {parent} --repo tool");
        assert_eq!(seen["fix"], json!(command), "{seen}");
        assert!(check(server, &id).get("fix").is_none());
    });
}

/// What stopped the parent's move to main before there was a fork. While the
/// move waits for the fork, nobody can do anything about it.
#[test]
fn a_move_that_waits_for_a_fork_is_not_reported_as_stuck() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let parent = session(server);
        let (repo, now) = (repo_name("tool"), SystemTime::now());
        let store = &core.store;
        let at = store.session(&parent).unwrap().unwrap().manifest.repos[&repo].clone();
        let (base, head) = (&at.base, &at.head);
        let made = store.enroll_main(&parent, &repo, base, head, &base.tree, None, now);
        made.unwrap();
        let row = store.rebase_pending_of(&parent, &repo).unwrap().unwrap();
        let why = json!({ "holders": [{ "pid": 123, "command": "zsh" }], "count": 1 });
        for _ in 0..3 {
            let put_off = store.defer_pending(&parent, &repo, row.rev, "open_files", &why, now);
            put_off.unwrap();
        }
        let stuck = || {
            let seen = d.daemon_status(false).unwrap();
            let all = seen["warnings"].as_array().unwrap().iter();
            all.filter(|w| w.get("AutoRebaseStuck").is_some()).count()
        };
        let hook = || {
            let ask = json!({ "session": parent, "check": true, "hook": true });
            ok(call(server, "sync", ask))["upstream"]["repos"]["tool"]["auto"].clone()
        };
        let note = || {
            status(server, &parent)["notes"][0]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(stuck(), 1);

        let id = fork(server, &parent);
        assert_eq!(stuck(), 0);
        let held = hook();
        assert_eq!(
            (&held["state"], &held["reason"]),
            (&json!("waiting"), &json!("held_by_forks")),
            "{held}"
        );
        for key in ["detail", "escalated_at", "escalation_new"] {
            assert!(held.get(key).is_none(), "{key}: {held}");
        }
        assert!(note().ends_with("waits until the forks of this session are removed"));
        let row = &status(server, &parent)["rebase_pending"][0];
        assert_eq!(
            (&row["reason"], row.get("holders")),
            (&held["reason"], None)
        );

        let ask = json!({ "session": id, "discard": false });
        ok(call(server, "rm", ask));
        assert_eq!(stuck(), 1);
        let free = hook();
        assert_eq!(
            (&free["state"], &free["reason"], &free["escalation_new"]),
            (&json!("deferred"), &json!("open_files"), &json!(true)),
            "{free}"
        );
        assert!(note().contains("deferred (open_files"), "{}", note());
    });
}

/// The human approves new dependencies of main. The fork stays where it is and
/// does not keep the proposal open.
#[test]
fn an_approved_rollout_leaves_the_fork_and_is_complete() {
    let fx = Dfx::new();
    let (confirmer, _, _) = fx.confirmer(vec![Verdict::pass()]);
    let core = fx.prepare_with(confirmer).unwrap();
    with_server(&core, |_, _, server| {
        let (parent, id) = {
            let parent = session(server);
            let id = fork(server, &parent);
            (parent, id)
        };
        let repo = repo_name("tool");
        let main = fx.main("tool");
        let head = fx
            .sb
            .commit(&main, &[("package.json", NEW_DEP.as_bytes())], "deps");
        fx.sb.git(&main, &["push", "-q", "origin", "main"]);
        let head = strata_types::CommitOid::try_from(head).unwrap();
        let _catalog = core.admit();
        let git = &core.gits[&repo];
        git.fetch("origin", "main").unwrap();
        let tree = git.tree_of(&head).unwrap();
        let ctx = strata_deps::Ctx {
            store: &core.store,
            paths: &core.config.paths,
            repo: &repo,
            cfg: &core.config.repos[&repo],
            git,
            env: &core.env,
            locks: &core.locks,
        };
        let proposal = strata_deps::observe_main(&ctx, &tree, &head, &main);
        let proposal = proposal.unwrap().unwrap();

        let open = |s: &SessionId| {
            let seen = status(server, s)["workspaces"]["tool"]["pending"].clone();
            let ids = seen.as_array().unwrap().iter();
            ids.map(|p| p["id"].clone()).collect::<Vec<_>>()
        };
        assert_eq!(open(&parent), [json!(proposal.id)]);
        assert!(open(&id).is_empty(), "no approval moves it");

        let ask = json!({ "proposal": proposal.id, "sessions": null });
        let done = ok(call(server, "deps_approve", ask));
        let of = |s: &SessionId| {
            let rows = done["results"].as_array().unwrap();
            rows.iter().find(|r| r["session"] == json!(s)).unwrap()
        };
        assert_eq!(of(&parent)["kind"], "moved", "{done:#}");
        assert_eq!(of(&id)["kind"], "skipped", "{done:#}");
        let why = json!({ "kind": "Fork", "parent": parent });
        assert_eq!(of(&id)["detail"], why);
        assert_eq!(done["proposal"]["state"], json!({ "kind": "Applied" }));
    });
}

/// Each request gets a fork of its own, however many wait for a place.
#[test]
fn forks_asked_for_at_the_same_time_are_all_made() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    serving(&d, || {
        let ask = |method: &str, params: Value| over_socket(&fx.socket(), method, params);
        let made = ask("new", json!({ "ticket": null, "repos": ["tool"] }));
        let parent = id_of(&made["session"]);
        write(&core, &parent, "tool", "not published\n");
        let snap = ask("snapshot_create", json!({ "session": parent }));
        let snap = one(&snap["snapshot"]);
        let ids: Vec<SessionId> = std::thread::scope(|s| {
            let asked: Vec<_> = (0..6)
                .map(|_| s.spawn(|| id_of(&ask("fork", snap.clone()))))
                .collect();
            asked.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 6);
        for id in &ids {
            let text = fs::read_to_string(ws(&core, id, "tool").join("src/index.ts"));
            assert_eq!(text.unwrap(), "not published\n", "{id}");
        }
        let forks = core.store.forks_of(&parent).unwrap();
        assert_eq!(forks.len(), 6);
    });
}

#[test]
fn a_closing_daemon_starts_no_fork() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let snap = create(server, &parent);
        core.locks.shutdown();
        let no = call(server, "fork", one(&snap));
        assert_eq!(refused(&no), ("ReadOnly", "shutting_down"));
        assert_eq!(core.store.forks_of(&parent).unwrap(), []);
    });
}

#[test]
fn a_request_that_cannot_work_creates_nothing() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let parent = session(server);
        let snap = create(server, &parent);
        let old = expired(&core, d, parent.clone());
        let asks = [
            (json!({ "snapshot": "snap-missingx" }), "no_such_snapshot"),
            (json!({ "snapshot": old }), "snapshot_expired"),
            (
                json!({ "snapshot": snap["id"], "ticket": "bad\nname" }),
                "", // as for `new`
            ),
            (
                json!({ "snapshot": snap["id"], "agent": "Not A Name" }),
                "agent",
            ),
        ];
        for (ask, why) in asks {
            let no = call(server, "fork", ask);
            assert_eq!(refused(&no), ("InvalidInput", why), "{no:#}");
        }
        ok(call(server, "snapshot_drop", one(&snap)));
        let no = call(server, "fork", one(&snap));
        assert_eq!(refused(&no), ("InvalidInput", "snapshot_state"));
        assert_eq!(core.store.sessions().unwrap().len(), 1);
        assert_eq!(core.store.forks_of(&parent).unwrap(), []);
    });
}

/// The parent and the snapshot are gone, the store keeps nothing that it does
/// not have to, and the daemon was restarted. The fork still has all of its
/// content.
#[test]
fn a_fork_works_on_without_its_parent() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let mut id = None;
    with_server(&core, |_, _, server| {
        let parent = session(server);
        fs::write(ws(&core, &parent, "tool").join("new.txt"), "from it\n").unwrap();
        let snap = create(server, &parent);
        let child = id_of(&ok(call(server, "fork", one(&snap))));
        fs::remove_file(ws(&core, &parent, "tool").join("new.txt")).unwrap();
        ok(call(
            server,
            "rm",
            json!({ "session": parent, "discard": false }),
        ));
        ok(call(server, "snapshot_drop", one(&snap)));
        // The `gc` RPC would spare what is less than some days old.
        core.store.arm(strata_store::Seam::AgeFloor { secs: 0 });
        core.store.gc(Duration::ZERO).unwrap();
        assert!(core.store.session(&parent).unwrap().is_none());
        id = Some(child);
    });
    let id = id.unwrap();
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let seen = status(server, &id);
        assert_eq!(seen["state"], "Active");
        assert_eq!(seen["workspaces"]["tool"]["health"], "Ok", "{seen:#}");
        let file = ws(&core, &id, "tool").join("new.txt");
        fs::write(&file, "changed\n").unwrap();
        let start = core.store.fork_of(&id).unwrap().unwrap();
        let start = start.repos[&repo_name("tool")].checkpoint.unwrap();
        let ask = json!({ "session": id, "checkpoint": start, "repo": "tool", "paths": null });
        ok(call(server, "restore", ask));
        assert_eq!(fs::read_to_string(&file).unwrap(), "from it\n");
    });
}

/// The parent published what its fork also holds, and both are marked done.
/// Only the parent's work has landed: a fork's never does.
#[test]
fn auto_close_leaves_a_fork_alone() {
    let fx = support::close::opted_in(&["tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        fs::write(ws(&core, &parent, "tool").join("new.txt"), "work\n").unwrap();
        let id = fork(server, &parent);
        let done = json!({ "session": id, "state": "done", "agent": "codex" });
        ok(call(server, "mark", done));
        let out = support::close::publish(server, &core, &parent, "tool", &["new.txt"]);
        let out = ok(out);
        assert_eq!(out["closed"], true, "{out:#}");
        let state = |s: &SessionId| core.store.session(s).unwrap().unwrap().lifecycle;
        assert_eq!(
            (state(&parent), state(&id)),
            (Lifecycle::Removed, Lifecycle::Active)
        );
        assert!(!out.to_string().contains(id.as_str()), "{out:#}");
    });
}

/// The parent's work has landed and its agent called it done. As long as a fork
/// can bring more, no push of another session closes it.
#[test]
fn auto_close_spares_a_parent_that_a_fork_can_be_merged_into() {
    let fx = support::close::opted_in(&["tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let parent = session(server);
        let done = json!({ "session": parent, "state": "done", "agent": "codex" });
        ok(call(server, "mark", done));
        let snap = create(server, &parent);
        let state = || core.store.session(&parent).unwrap().unwrap().lifecycle;
        let push = |path: &str| {
            let other = session(server);
            fs::write(ws(&core, &other, "tool").join(path), "work\n").unwrap();
            let out = support::close::publish(server, &core, &other, "tool", &[path]);
            ok(out)
        };
        let spared = |out: &Value| {
            assert_eq!(state(), Lifecycle::Active, "{out:#}");
            assert!(!out.to_string().contains(parent.as_str()), "{out:#}");
        };

        // The fork is made after the push listed the sessions it may close.
        let phase = "auto_close.after_enumerate".to_owned();
        d.sessions.arm(SessionSeam::PauseAt { phase });
        let (id, out) = std::thread::scope(|scope| {
            let pushing = scope.spawn(|| push("one.txt"));
            let paused = d.sessions.wait_paused_timeout(Duration::from_secs(300));
            let made = call(server, "fork", one(&snap));
            d.sessions.release();
            assert!(paused);
            (id_of(&ok(made)), pushing.join().unwrap())
        });
        spared(&out);
        spared(&push("again.txt"));

        let ask = json!({ "session": id, "discard": false });
        ok(call(server, "rm", ask));
        let out = push("two.txt");
        assert_eq!(state(), Lifecycle::Removed, "{out:#}");
    });
}
