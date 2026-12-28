//! Strict publish plans through the daemon's handlers (daemon.md, "Strict
//! publish plans"). What a plan pins and what expires it is tested in
//! strata-publish; here it is the replies, the approval, one run at a time and
//! what a run leaves alone.

#[path = "support/plans.rs"]
mod plans;
mod support;

use std::time::{Duration, SystemTime};

use plans::*;
use serde_json::{Value, json};
use strata_confirm::seams::Verdict;
use strata_daemon::handlers::catch_up_pass;
use strata_daemon::main_sync;
use strata_publish::PublishFault;
use support::close::new_only;
use support::snap::{call, create, ok, one, refused, with_server, write};
use support::*;

#[test]
fn a_plan_is_prepared_read_back_run_once_and_then_only_reported() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let (at_origin, before) = (origin(&fx, "tool"), delivered(&fx, &core, &s, "tool"));

        let plan = prepare(server, &core, &s, &["tool"]);
        assert_eq!(plan["state"], "not_started", "{plan:#}");
        assert_eq!(plan["validity"], json!({ "ok": true, "problems": [] }));
        let repo = &plan["repos"][0];
        assert_eq!(repo["batches"][0]["paths"], json!([FILE]));
        assert_eq!(repo["batches"][0]["files_total"], 1);
        assert_eq!(
            (&repo["diff"][0]["path"], &repo["diff_total"]),
            (&json!(FILE), &json!(1))
        );
        assert_eq!(repo["target"]["base"], json!(at_origin));
        assert_eq!(
            repo["checks"],
            json!({ "commands": [], "siblings": [] }),
            "{repo:#}"
        );
        assert_eq!(repo["confirm"], false);
        let idle = json!({
            "state": "not_started", "publish": null, "commit": null, "push": null,
            "attempts": 0, "steps": null, "stopped": null, "claimed": null, "updated": null,
        });
        assert_eq!(repo["execution"], idle);
        assert_eq!(origin(&fx, "tool"), at_origin, "a plan pushes nothing");
        assert_eq!(delivered(&fx, &core, &s, "tool"), before);
        assert_eq!(status(server, &plan), plan);

        let out = ok(execute(server, &plan));
        let done = &out["published"][0];
        assert_eq!(
            (&out["plan_id"], &out["state"]),
            (&plan["plan_id"], &json!("done"))
        );
        assert_eq!(done["commit"], json!(origin(&fx, "tool")));
        let commit = done["commit"].as_str().unwrap();
        assert_eq!(json!(fx.sb.tree_of(&fx.main("tool"), commit)), repo["tree"]);
        let after = status(server, &plan);
        let mut execution = after["repos"][0]["execution"].clone();
        for at in ["claimed", "updated"] {
            assert!(execution[at].take().is_string(), "{at}");
        }
        let steps = json!({
            "commit": "done", "ref": "done", "push": "done", "rebase": "done",
            "auto_close": "not_requested",
        });
        let ended = json!({
            "state": "pushed", "publish": done["id"], "commit": commit,
            "push": { "kind": "Pushed" }, "attempts": 1, "steps": steps, "stopped": null,
            "claimed": null, "updated": null,
        });
        assert_eq!(execution, ended);
        assert_eq!(
            (&after["state"], &after["validity"]),
            (&json!("done"), &Value::Null)
        );

        let end = delivered(&fx, &core, &s, "tool");
        let again = ok(execute(server, &plan));
        assert_eq!(again["published"], json!([]));
        let skipped = &again["already_published"][0];
        assert_eq!(
            (&skipped["commit"], &skipped["publish"]),
            (&done["commit"], &done["id"])
        );
        assert_eq!(delivered(&fx, &core, &s, "tool"), end, "nothing ran again");
    });
}

#[test]
fn a_plan_id_is_no_approval() {
    let fx = guarded();
    let (confirmer, log, _) = fx.confirmer(vec![Verdict::la(-2), Verdict::pass()]);
    let core = fx.prepare_with(confirmer).unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let at_origin = origin(&fx, "tool");
        let plan = prepare(server, &core, &s, &["tool"]);
        assert_eq!(plan["repos"][0]["confirm"], true);
        assert!(log.shown().is_empty(), "making a plan asks nobody");

        let before = delivered(&fx, &core, &s, "tool");
        let declined = execute(server, &plan);
        assert_eq!(refused(&declined).0, "NotConfirmed", "{declined:#}");
        assert_eq!(log.shown().len(), 1);
        assert_eq!(delivered(&fx, &core, &s, "tool"), before);
        assert_eq!(origin(&fx, "tool"), at_origin);

        // Declining spends nothing: the plan is as good as before.
        assert_eq!(status(server, &plan)["validity"]["ok"], true);
        let out = ok(execute(server, &plan));
        assert_eq!(out["published"][0]["commit"], json!(origin(&fx, "tool")));
        assert_eq!(log.shown().len(), 2, "every run asks");
        ok(execute(server, &plan));
        assert_eq!(log.shown().len(), 2, "but not for what is done");
    });
}

#[test]
fn an_edit_after_the_review_refuses_before_anyone_is_asked() {
    let fx = guarded();
    let (confirmer, log, _) = fx.confirmer(vec![Verdict::pass()]);
    let core = fx.prepare_with(confirmer).unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let plan = prepare(server, &core, &s, &["tool"]);
        let before = delivered(&fx, &core, &s, "tool");
        write(&core, &s, "tool", "edited since\n");

        let reply = execute(server, &plan);
        assert_eq!(refused(&reply), ("Drift", "plan_expired"), "{reply:#}");
        let detail = &reply["error"]["detail"];
        assert_eq!(
            (&detail["why"], &detail["repo"], &detail["paths"]),
            (&json!("source_changed"), &json!("tool"), &json!([FILE]))
        );
        assert_eq!(detail["plan"], plan["plan_id"]);
        assert_eq!(detail["plan_state"], "not_started");
        let fix = detail["fix"].as_str().unwrap();
        assert!(
            fix.starts_with("git-strata publish --prepare --from"),
            "{fix}"
        );
        assert!(log.shown().is_empty(), "{:?}", log.shown());
        assert_eq!(delivered(&fx, &core, &s, "tool"), before);

        // `publish_status` says the same without a run, and stops saying it
        // once the content is the reviewed one again.
        let now = status(server, &plan);
        assert_eq!(now["state"], "not_started");
        assert_eq!(now["validity"]["ok"], false);
        let problem = &now["validity"]["problems"][0];
        assert_eq!(problem["repo"], "tool");
        assert_eq!(problem["detail"]["paths"], json!([FILE]));
        write(&core, &s, "tool", "planned\n");
        assert_eq!(status(server, &plan)["validity"]["ok"], true);
    });
}

/// The daemon puts an idle workspace onto a newer main by itself, also between
/// a review and the run. Nothing under review changes by that.
#[test]
fn a_workspace_that_the_daemon_moved_keeps_its_plan() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |daemon, _, server| {
        let tool = repo_name("tool");
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let main = fx.main("tool");
        fx.sb
            .commit(&main, &[("src/next.ts", b"theirs\n")], "theirs");
        fx.sb.git(&main, &["push", "-q", "origin", "main"]);
        core.gits[&tool].fetch("origin", "main").unwrap();
        main_sync::reconcile(&core, &tool).unwrap();

        let plan = prepare(server, &core, &s, &["tool"]);
        let repo = &plan["repos"][0];
        let head = || {
            let record = core.store.session(&s).unwrap().unwrap();
            json!(record.manifest.repos[&tool].head)
        };
        assert_ne!(head(), repo["target"]["base"], "still behind main");
        catch_up_pass(daemon, SystemTime::now() + Duration::from_secs(3600));
        assert_eq!(head(), repo["target"]["base"], "moved onto it");

        let now = status(server, &plan);
        assert_eq!(now["validity"], json!({ "ok": true, "problems": [] }));
        let out = ok(execute(server, &plan));
        let commit = out["published"][0]["commit"].as_str().unwrap();
        assert_eq!(json!(fx.sb.tree_of(&main, commit)), repo["tree"]);
    });
}

#[test]
fn a_problem_in_a_later_repo_stops_the_plan_before_its_first_commit() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["front", "tool"]);
        write(&core, &s, "front", "planned\n");
        write(&core, &s, "tool", "planned\n");
        let plan = prepare(server, &core, &s, &["front", "tool"]);
        let before = delivered(&fx, &core, &s, "front");
        write(&core, &s, "tool", "edited since\n");

        let reply = execute(server, &plan);
        assert_eq!(refused(&reply), ("Drift", "plan_expired"), "{reply:#}");
        assert_eq!(reply["error"]["detail"]["repo"], "tool");
        assert_eq!(delivered(&fx, &core, &s, "front"), before);
        assert_eq!(states(server, &plan), ["not_started", "not_started"]);
    });
}

#[test]
fn two_callers_of_one_plan_get_one_run() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let plan = prepare(server, &core, &s, &["tool"]);
        let git = &core.gits[&repo_name("tool")];
        let gap = strata_publish::seams::pause(git, PublishFault::PauseBeforeCommit);
        let first = std::thread::scope(|scope| {
            let first = scope.spawn(|| execute(server, &plan));
            gap.wait_until_paused();
            let second = execute(server, &plan);
            let now = status(server, &plan);
            gap.release();
            assert_eq!(refused(&second), ("Busy", "plan_running"), "{second:#}");
            assert_eq!(
                (&now["state"], &now["validity"]),
                (&json!("running"), &Value::Null)
            );
            let execution = &now["repos"][0]["execution"];
            assert_eq!(
                (&execution["state"], &execution["steps"]["commit"]),
                (&json!("running"), &json!("running"))
            );
            first.join().unwrap()
        });
        let published = ok(first)["published"].clone();
        let late = ok(execute(server, &plan));
        assert_eq!(late["published"], json!([]));
        assert_eq!(
            late["already_published"][0]["commit"],
            published[0]["commit"]
        );
        let log = fx.sb.git(
            &fx.sb.path("tool-origin.git"),
            &["log", "--format=%s", "main"],
        );
        assert_eq!(
            log.lines().count(),
            2,
            "the fixture's commit and one more: {log}"
        );
    });
}

/// One repo pushed, one committed with its push refused, one not started: the
/// next run takes the last one only, and the refused push stays a person's.
#[test]
fn a_run_stops_at_a_refused_push_and_the_next_goes_on_behind_it() {
    let fx = Dfx::with(&["admin", "front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let repos = ["admin", "front", "tool"];
        let s = new_only(server, &repos);
        for repo in repos {
            write(&core, &s, repo, "planned\n");
        }
        let plan = prepare(server, &core, &s, &repos);
        refuse_pushes(&fx, "front", true);
        let (front, tool) = (origin(&fx, "front"), origin(&fx, "tool"));

        let reply = execute(server, &plan);
        assert_eq!(reply["ok"], false, "{reply:#}");
        let detail = &reply["error"]["detail"];
        assert_eq!(
            (&detail["repo"], &detail["kind"]),
            (&json!("front"), &json!("PushRefused"))
        );
        assert_eq!(detail["plan"], plan["plan_id"]);
        assert_eq!(detail["plan_state"], "partial");
        assert_eq!(detail["published_before"][0]["repo"], "admin");
        assert_eq!(states(server, &plan), ["pushed", "rejected", "not_started"]);
        let now = status(server, &plan);
        assert_eq!(
            (&now["state"], &now["validity"]["ok"]),
            (&json!("partial"), &json!(true))
        );
        // The refusal is the push's alone: the commit is done.
        let steps = &now["repos"][1]["execution"]["steps"];
        assert_eq!(
            (&steps["commit"], &steps["ref"], &steps["push"]),
            (&json!("done"), &json!("done"), &json!("rejected"))
        );
        assert_eq!(now["repos"][2]["execution"]["attempts"], 0);
        assert_eq!(
            (origin(&fx, "front"), origin(&fx, "tool")),
            (front.clone(), tool)
        );

        refuse_pushes(&fx, "front", false);
        let out = ok(execute(server, &plan));
        assert_eq!(out["published"][0]["repo"], "tool");
        assert_eq!(out["published"].as_array().unwrap().len(), 1);
        let skipped = out["already_published"].as_array().unwrap();
        let skipped: Vec<_> = skipped
            .iter()
            .map(|e| (&e["repo"], &e["push"]["kind"]))
            .collect();
        let (admin, refused) = (
            (json!("admin"), json!("Pushed")),
            (json!("front"), json!("Refused")),
        );
        assert_eq!(skipped, [(&admin.0, &admin.1), (&refused.0, &refused.1)]);
        assert_eq!(origin(&fx, "front"), front, "no run pushes it again");
        assert_eq!(out["state"], "partial");

        ok(call(server, "push", json!({ "repo": "front" })));
        assert_eq!(states(server, &plan), ["pushed", "pushed", "pushed"]);
        assert_eq!(status(server, &plan)["state"], "done");
    });
}

#[test]
fn what_has_landed_is_not_planned_again() {
    let mut fx = Dfx::with(&["front", "tool"]);
    // The post-publish rebase waits, so the workspace goes on showing what it
    // published as its own change.
    for rc in fx.config.repos.values_mut() {
        rc.rebase.quiet_secs = 3600;
    }
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["front", "tool"]);
        write(&core, &s, "tool", "landed\n");
        let published = ok(publish(server, &core, &s, "tool"));
        let landed = &published["published"][0];

        let none = prepare(server, &core, &s, &["tool"]);
        assert_eq!(
            (&none["plan_id"], &none["state"]),
            (&Value::Null, &json!("done"))
        );
        assert_eq!(none["landed"][0]["commit"], landed["commit"], "{none:#}");
        assert!(
            core.store
                .live_plans(std::time::SystemTime::now())
                .unwrap()
                .is_empty()
        );

        // Beside something to publish it is a proof the plan carries, and new
        // content under it counts.
        write(&core, &s, "front", "planned\n");
        let plan = prepare(server, &core, &s, &["front", "tool"]);
        assert_eq!(plan["repos"].as_array().unwrap().len(), 1);
        assert_eq!(plan["landed"][0]["publish"], landed["id"]);
        assert_eq!(status(server, &plan)["validity"]["ok"], true);
        write(&core, &s, "tool", "newer\n");
        let reply = execute(server, &plan);
        assert_eq!(refused(&reply), ("Drift", "plan_expired"), "{reply:#}");
        assert_eq!(reply["error"]["detail"]["repo"], "tool");
        assert_eq!(states(server, &plan), ["not_started"]);

        write(&core, &s, "tool", "landed\n");
        let out = ok(execute(server, &plan));
        assert_eq!(out["published"][0]["repo"], "front");
        assert_eq!(out["already_published"][0]["commit"], landed["commit"]);
    });
}

#[test]
fn a_request_that_cannot_be_planned_leaves_no_plan() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let empty = json!({ "group": group(vec![]) });
        let reply = call(server, "publish_prepare", empty);
        assert_eq!(refused(&reply).0, "InvalidInput");

        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let cp = checkpoint(&core, &s, "tool");
        let nothing = json!({ "group": group(vec![batch(&s, "tool", cp.id, &["no/such/file"])]) });
        let reply = call(server, "publish_prepare", nothing);
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["detail"]["repo"], "tool", "{reply:#}");
        assert!(
            core.store
                .live_plans(std::time::SystemTime::now())
                .unwrap()
                .is_empty()
        );

        let unknown = json!({ "plan_id": "plan-abcdefgh" });
        assert_eq!(
            refused(&execute(server, &unknown)),
            ("InvalidInput", "no_such_plan")
        );
        let one = json!({ "plan": "plan-abcdefgh" });
        let reply = call(server, "publish_status", one);
        assert_eq!(refused(&reply), ("InvalidInput", "no_such_plan"));
    });
}

/// What a session publishes itself moves it, also while it has forks. The plan
/// ends like any other, and the fork stays on the base it was made on.
#[test]
fn a_plan_of_a_session_with_a_fork_moves_only_the_session() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = new_only(server, &["tool"]);
        write(&core, &parent, "tool", "planned\n");
        let made = ok(call(server, "fork", one(&create(server, &parent))));
        let fork = serde_json::from_value(made["manifest"]["id"].clone()).unwrap();
        let head = |s| {
            let session = core.store.session(s).unwrap().unwrap();
            let ws = &session.manifest.repos[&repo_name("tool")];
            ws.head.to_string()
        };
        let before = head(&fork);

        let plan = prepare(server, &core, &parent, &["tool"]);
        let out = ok(execute(server, &plan));
        assert_eq!(out["state"], "done", "{out:#}");
        let left = status(server, &plan)["repos"][0]["execution"].clone();
        assert_eq!(left["steps"]["rebase"], "done", "{left:#}");
        assert_eq!(left["commit"], json!(origin(&fx, "tool")));
        assert_eq!((head(&parent), head(&fork)), (origin(&fx, "tool"), before));
    });
}

#[test]
fn validate_group_refuses_a_late_failure_before_any_claim_or_confirmation() {
    let mut fx = Dfx::with(&["shared", "web"]);
    let flag = fx.sb.path("permit");
    let flag_path = flag.display();
    fx.config
        .repos
        .get_mut(&repo_name("shared"))
        .unwrap()
        .publish
        .confirm = true;
    let web = fx.config.repos.get_mut(&repo_name("web")).unwrap();
    web.check_siblings = vec![repo_name("shared")];
    web.checks = vec!["grep -q interface ../shared/src/index.ts".into()];
    web.group_checks = vec![format!("test -f {flag_path}")];
    fx.write_config();
    let (confirmer, log, _) = fx.confirmer(vec![Verdict::pass()]);
    let core = fx.prepare_with(confirmer).unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["shared", "web"]);
        write(&core, &s, "shared", "new interface\n");
        write(&core, &s, "web", "new client\n");
        let repos = ["shared", "web"];
        let ask = json!({"group":request(&core, &s, &repos), "validate_group":true});
        let before = repos.map(|r| delivered(&fx, &core, &s, r));
        let failure = call(server, "publish_prepare", ask.clone());
        assert_eq!(refused(&failure).0, "CheckFailed", "{failure:#}");
        let d = &failure["error"]["detail"];
        assert_eq!(d["repo"], "web");
        assert_eq!(d["check_kind"], "group_checks");
        assert_eq!(d["group_validation"]["repos"][1]["status"], "failed");
        assert!(core.store.live_plans(SystemTime::now()).unwrap().is_empty());
        assert_eq!(before, repos.map(|r| delivered(&fx, &core, &s, r)));

        std::fs::write(&flag, b"ok").unwrap();
        let plan = ok(call(server, "publish_prepare", ask));
        assert_eq!(status(server, &plan), plan);
        let checked = &plan["group_validation"];
        assert_eq!(checked["rollout_order"], "unverified");
        assert_eq!(checked["repos"][1]["checks_ran"], 1);
        assert_eq!(checked["repos"][1]["group_checks_ran"], 1);
        std::fs::remove_file(&flag).unwrap();
        let stopped = execute(server, &plan);
        assert_eq!(refused(&stopped).0, "CheckFailed", "{stopped:#}");
        assert_eq!(stopped["error"]["detail"]["plan_state"], "not_started");
        assert!(log.shown().is_empty(), "preflight precedes confirmation");
        assert!(core.store.publishes().unwrap().is_empty());
        assert_eq!(before, repos.map(|r| delivered(&fx, &core, &s, r)));
        assert_eq!(states(server, &plan), ["not_started", "not_started"]);

        std::fs::write(&flag, b"ok").unwrap();
        let published = ok(execute(server, &plan));
        assert_eq!(published["state"], "done");
        assert_eq!(published["published"][1]["checks_ran"], 1);
        assert_eq!(log.shown().len(), 1);
        std::fs::remove_file(&flag).unwrap();
        assert_eq!(ok(execute(server, &plan))["published"], json!([]));
        assert_eq!(log.shown().len(), 1, "no replay");
    });
}

#[test]
fn validate_group_rechecks_mandatory_checks_even_without_extra_commands() {
    let mut fx = Dfx::with(&["a", "b"]);
    let flag = fx.sb.path("permit");
    fx.config.repos.get_mut(&repo_name("b")).unwrap().checks =
        vec![format!("test -f {}", flag.display())];
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let repos = ["a", "b"];
        let s = new_only(server, &repos);
        for name in repos {
            write(&core, &s, name, "change\n");
        }
        let group = request(&core, &s, &repos);
        let ordinary = ok(call(server, "publish_prepare", json!({"group":group})));
        assert!(ordinary.get("group_validation").is_none());
        std::fs::write(&flag, b"ok").unwrap();
        let plan = ok(call(
            server,
            "publish_prepare",
            json!({"group":group,"validate_group":true}),
        ));
        std::fs::remove_file(&flag).unwrap();
        let stopped = execute(server, &plan);
        assert_eq!(refused(&stopped).0, "CheckFailed");
        assert_eq!(stopped["error"]["detail"]["check_kind"], "checks");
        assert_eq!(stopped["error"]["detail"]["repo"], "b");
        assert!(core.store.publishes().unwrap().is_empty());
        assert_eq!(states(server, &plan), ["not_started", "not_started"]);
    });
}

#[test]
fn validate_group_resume_refuses_a_delivered_candidate_that_has_moved() {
    let mut fx = Dfx::with(&["shared", "web"]);
    let web = fx.config.repos.get_mut(&repo_name("web")).unwrap();
    web.publish.confirm = true;
    web.group_checks = vec!["grep -q interface ../shared/src/index.ts".into()];
    web.check_siblings = vec![repo_name("shared")];
    fx.write_config();
    let (confirmer, log, _) = fx.confirmer(vec![Verdict::la(-2), Verdict::pass()]);
    let core = fx.prepare_with(confirmer).unwrap();
    with_server(&core, |_, _, server| {
        let repos = ["shared", "web"];
        let s = new_only(server, &repos);
        write(&core, &s, "shared", "interface V1\n");
        write(&core, &s, "web", "uses V1\n");
        let ask = json!({"group":request(&core, &s, &repos), "validate_group":true});
        let plan = ok(call(server, "publish_prepare", ask));
        assert_eq!(refused(&execute(server, &plan)).0, "NotConfirmed");
        assert_eq!(states(server, &plan), ["pushed", "not_started"]);
        assert_eq!(status(server, &plan)["validity"]["ok"], true);
        let before = delivered(&fx, &core, &s, "web");
        let other = new_only(server, &["shared"]);
        write(&core, &other, "shared", "different API\n");
        ok(publish(server, &core, &other, "shared"));
        let retry = execute(server, &plan);
        assert_eq!(refused(&retry), ("Drift", "plan_expired"), "{retry:#}");
        let detail = &retry["error"]["detail"];
        assert_eq!(detail["why"], "group_candidate_moved");
        assert_eq!(detail["repo"], "shared");
        assert!(detail["fix"].as_str().unwrap().contains("--validate-group"));
        assert_eq!(status(server, &plan)["validity"]["ok"], false);
        assert_eq!(log.shown().len(), 1, "no second confirmation");
        assert_eq!(delivered(&fx, &core, &s, "web"), before);
    });
}
