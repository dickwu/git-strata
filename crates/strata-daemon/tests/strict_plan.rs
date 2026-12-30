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

mod memory {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use strata_confirm::Confirmer;
    use strata_daemon::memory::{Binding, format::Projection, read, retention};
    use strata_daemon::startup::{self, Core};
    use strata_gitio::Git;
    use strata_types::{Code, PlanId, RepoName, RunId, SessionId};

    const AT: &str = "2026-12-29T12:00:00Z";

    fn observe_opens(
        fx: &Dfx,
        confirmer: Confirmer,
        observe: impl Fn(&Git) + Clone + Send + Sync + 'static,
    ) -> Core {
        fx.seed_pins();
        let opts = fx.options();
        let fixture = opts.fixture.clone().unwrap();
        startup::prepare(opts, confirmer, &move |path| {
            let git = fixture.open_git(path)?;
            observe(&git);
            Ok(git)
        })
        .unwrap()
    }

    fn assert_read_only(git: &Git) {
        assert!(git.take_sync_events().is_empty());
        for call in git.take_git_calls() {
            assert!(
                call.args.iter().any(|arg| match arg.to_str() {
                    Some("config") => call.args.iter().any(|a| a == "--get-regexp"),
                    Some(
                        "for-each-ref" | "rev-parse" | "merge-base" | "log" | "cat-file"
                        | "show-ref",
                    ) => true,
                    _ => false,
                }),
                "{:?}",
                call.args
            );
        }
    }

    struct Observation {
        root: File,
        run: RunId,
        session: SessionId,
        plan: PlanId,
        bindings: BTreeMap<RepoName, Binding>,
        dir: PathBuf,
    }

    impl Observation {
        // Write a synthetic completed round in the runner's wire formats.
        // The real flow verifier must accept it before the daemon sees any
        // candidate facts. No workspace or exported input needs to survive.
        fn new(core: &Core, session: &SessionId, doc: &Value, paths: Value) -> Self {
            let run: RunId = "r-abcdefgh23".to_owned().try_into().unwrap();
            let plan: PlanId = serde_json::from_value(doc["plan_id"].clone()).unwrap();
            let dir = core.store.root().join("handoff").join(run.as_str());
            for child in ["flow", "reviews/r1-code"] {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir.join(child))
                    .unwrap();
            }
            let put = |name: &str, bytes: &[u8]| {
                let mut file = File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(dir.join(name))
                    .unwrap();
                file.write_all(bytes).unwrap();
            };
            let document = |name, data: Value| put(name, &serde_json::to_vec(&data).unwrap());
            let inputs = dir.join("flow").join(plan.as_str()).join("inputs");
            let mut targets = json!({});
            let mut trees = json!({});
            for repo in doc["repos"].as_array().unwrap() {
                let name = repo["repo"].as_str().unwrap();
                trees[name] = json!({"base_tree":repo["target"]["base_tree"],"tree":repo["tree"]});
                targets[name] = json!({"workspace":inputs.join("src").join(name)});
            }
            let evidence: strata_flow::run::Evidence = serde_json::from_value(json!({
                "run_id":run,"round":1,"scope":"code",
                "version":{"plan_id":plan,"repos":trees,"inputs":"b".repeat(64)}
            }))
            .unwrap();
            // The runner saves its own compact field order in run.json.
            let version = serde_json::to_string(&evidence.version).unwrap();
            let verdict = format!(
                r#"{{"schema_version":2,"run_id":"{run}","kind":"review","round":1,"scope":"code","version":{version},"status":"approved","blocking":0,"non_blocking":0,"summary":"private-review","findings":"findings.md","created":"{AT}"}}"#
            );
            put(".lock", b"");
            put("flow/run.lock", b"123\n");
            put("reviews/r1-code/verdict.json", verdict.as_bytes());
            document(
                "manifest.json",
                json!({
                    "schema_version":1,"run_id":run,"created":AT,"updated":AT,"created_by":{"pid":123},
                    "flow":"ship","session":session,"ticket":null,"repos":{},"root":dir,"state":"open",
                    "closed_at":null,"session_gone_at":null,"retention":{"keep_days":14},"steps":[],"reviews":[]
                }),
            );
            document(
                "reviews/r1-code/request.json",
                json!({
                    "schema_version":2,"run_id":run,"round":1,"scope":"code","version":evidence.version,
                    "created":AT,"target":{"session":session,"repos":targets,"diff_hint":inputs.join("diff.json")},
                    "previous":null,"expects":{"findings":"findings.md","verdict":"verdict.json"}
                }),
            );
            document(
                "flow/resolved.json",
                json!({
                    "schema_version":1,"name":"ship","repo":doc["repos"][0]["repo"],
                    "strict_publish":{"paths":paths,"tests":["unit"]},"steps":[
                        {"name":"unit","run":"exit 1"},
                        {"name":"review","review_loop":{"scope":"code","review":{"run":"exit 1"},"fix":{"run":"exit 1"}}},
                        {"name":"publish","gate":"publish"}
                    ]
                }),
            );
            let step = |index, name, exit: Option<i32>, reason: Option<&str>| {
                json!({
                    "index":index,"name":name,"status":"ok","attempts":1,"exit":exit,"reason":reason,
                    "started":AT,"ended":AT,"evidence":evidence
                })
            };
            document(
                "flow/run.json",
                json!({
                    "schema_version":2,"run_id":run,"state":"completed","flow":"ship","session":session,
                    "seq":2,"created":AT,"updated":AT,"day_anchor":"2026-12-29",
                    "cursor":{"step":3,"name":"publish","attempt":1,"phase":"done","review_round":1},
                    "steps":[step(1,"unit",Some(0),None),step(2,"review",None,None),step(3,"publish",None,Some("plan_done"))],
                    "vars":{"private":"private-input"},"verdict":verdict,"evidence":evidence,"skip":[],"locks":[],
                    "transitions":[{"seq":1,"to":"running","at":AT},{"seq":2,"from":"running","to":"completed","at":AT}]
                }),
            );

            let bindings = read(core, session, None, None, |_, b| b.clone())
                .unwrap()
                .into_iter()
                .filter(|(name, _)| evidence.version.repos.contains_key(name))
                .map(|(name, b)| (name, b.unwrap()))
                .collect();
            Self {
                root: File::open(core.store.root()).unwrap(),
                run,
                session: session.clone(),
                plan,
                bindings,
                dir,
            }
        }

        fn verify(
            &self,
            core: &Core,
        ) -> strata_daemon::Result<Option<BTreeMap<RepoName, Projection>>> {
            core.verified_memory(
                &self.root,
                &self.run,
                &self.session,
                &self.plan,
                &self.bindings,
            )
        }
    }

    fn note(projection: Projection) -> String {
        let edition = retention::insert(None, projection).unwrap().unwrap();
        let mut notes = edition
            .bundle()
            .iter()
            .filter(|(name, _)| !name.ends_with("index.md"));
        let bytes = notes.next().unwrap().1;
        assert!(notes.next().is_none());
        String::from_utf8(bytes.clone()).unwrap()
    }

    #[test]
    fn mixed_delivery_uses_the_full_diff_and_has_no_side_effects() {
        let mut fx = Dfx::with(&["api", "web", "helper"]);
        fx.config
            .repos
            .get_mut(&repo_name("api"))
            .unwrap()
            .publish
            .push = false;
        let web = fx.config.repos.get_mut(&repo_name("web")).unwrap();
        web.publish.confirm = true;
        web.check_siblings = vec![repo_name("helper")];
        fx.write_config();
        let (confirmer, log, _) = fx.confirmer(vec![Verdict::pass()]);
        let opened = Arc::new(Mutex::new(Vec::new()));
        let record = opened.clone();
        let core = observe_opens(&fx, confirmer, move |git| {
            record.lock().unwrap().push(git.clone())
        });
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["api", "web", "helper"]);
            write(&core, &s, "api", "api change\n");
            let web = ws(&core, &s, "web");
            for i in 0..201 {
                fs::write(web.join(format!("src/private-{i}")), "change\n").unwrap();
            }
            let group = group(vec![
                batch(&s, "api", checkpoint(&core, &s, "api").id, &[FILE]),
                batch(&s, "web", checkpoint(&core, &s, "web").id, &["src"]),
            ]);
            let plan = ok(call(server, "publish_prepare", json!({"group":group})));
            assert_eq!(plan["repos"][1]["diff"].as_array().unwrap().len(), 200);
            assert_eq!(plan["repos"][1]["diff_total"], 201);
            let observation =
                Observation::new(&core, &s, &plan, json!({"api":[FILE],"web":["src"]}));
            assert!(observation.verify(&core).is_err());
            assert_eq!(ok(execute(server, &plan))["state"], "done");
            assert_eq!(log.shown().len(), 1);

            let before = || {
                (
                    core.store.publish_plan(&observation.plan).unwrap(),
                    core.store.plan_results(&observation.plan).unwrap(),
                    core.store.publishes().unwrap(),
                    core.store.sync_counts(),
                    ["api", "web", "helper"]
                        .map(|r| (delivered(&fx, &core, &s, r), origin(&fx, r))),
                )
            };
            let previous = before();
            opened.lock().unwrap().clear();
            for git in core.gits.values() {
                git.take_git_calls();
                git.take_sync_events();
            }
            let mut verified = observation.verify(&core).unwrap().unwrap();
            assert_eq!(verified.len(), 2);
            let local = note(verified.remove(&repo_name("api")).unwrap());
            let sent = note(verified.remove(&repo_name("web")).unwrap());
            assert!(
                local.contains("result committed") && local.contains("x-strata-changed-paths: 1\n")
            );
            assert!(
                sent.contains("result pushed") && sent.contains("x-strata-changed-paths: 201\n")
            );
            for text in [&local, &sent] {
                assert!(text.contains(AT));
                for marker in [
                    "private-",
                    "helper",
                    s.as_str(),
                    observation.plan.as_str(),
                    observation.run.as_str(),
                ] {
                    assert!(!text.contains(marker));
                }
            }
            assert_eq!(log.shown().len(), 1);
            assert_eq!(before(), previous);
            assert!(!core.store.root().join("memory").exists());
            for git in core.gits.values().chain(opened.lock().unwrap().iter()) {
                assert_read_only(git);
            }

            // Sending a local-only commit later never upgrades its note.
            ok(call(server, "push", json!({"repo":"api"})));
            assert_eq!(
                origin(&fx, "api"),
                previous.1[0].commit.as_ref().unwrap().as_str()
            );
            let mut after = observation.verify(&core).unwrap().unwrap();
            assert_eq!(note(after.remove(&repo_name("api")).unwrap()), local);
        });
    }

    #[test]
    fn a_running_plan_waits_but_an_auto_closed_session_is_not_needed() {
        let fx = support::close::opted_in(&["tool"]);
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "planned\n");
            let plan = prepare(server, &core, &s, &["tool"]);
            let observation = Observation::new(&core, &s, &plan, json!({"tool":[FILE]}));
            let git = &core.gits[&repo_name("tool")];
            let gap = strata_publish::seams::pause(git, PublishFault::PauseBeforeCommit);
            let out = std::thread::scope(|scope| {
                let running = scope.spawn(|| execute(server, &plan));
                gap.wait_until_paused();
                let busy = observation.verify(&core);
                gap.release();
                assert_eq!(busy.unwrap_err().code, Code::Busy);
                ok(running.join().unwrap())
            });
            assert_eq!(out["auto_close"]["sessions"][s.as_str()]["closed"], true);
            assert!(!ws(&core, &s, "tool").exists());
            let proof = observation.verify(&core).unwrap().unwrap();
            assert_eq!(proof.len(), 1);
            assert!(!ws(&core, &s, "tool").exists());
            let superseded = "plan-bbbbbbbb".to_owned().try_into().unwrap();
            assert!(
                core.verified_memory(
                    &observation.root,
                    &observation.run,
                    &s,
                    &superseded,
                    &observation.bindings
                )
                .unwrap()
                .is_none()
            );

            let lock = File::open(observation.dir.join("flow/run.lock")).unwrap();
            lock.try_lock().unwrap();
            assert_eq!(observation.verify(&core).unwrap_err().code, Code::Busy);
            drop(lock);
            let verdict = observation.dir.join("reviews/r1-code/verdict.json");
            fs::remove_file(&verdict).unwrap();
            assert!(observation.verify(&core).is_err());
            assert!(!verdict.exists());
        });
    }

    #[test]
    fn a_landed_selector_needs_its_original_publish_but_earns_no_extra_note() {
        let fx = Dfx::new();
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "already delivered\n");
            let previous = ok(publish(server, &core, &s, "tool"));
            let id = previous["published"][0]["id"].as_u64().unwrap();
            let next = "src/next.ts";
            fs::write(ws(&core, &s, "tool").join(next), "new\n").unwrap();
            let group = group(vec![batch(
                &s,
                "tool",
                checkpoint(&core, &s, "tool").id,
                &[FILE, next],
            )]);
            let plan = ok(call(server, "publish_prepare", json!({"group":group})));
            assert_eq!(plan["landed"][0]["publish"], id);
            assert_eq!(plan["repos"][0]["batches"][0]["paths"], json!([next]));
            let observation = Observation::new(&core, &s, &plan, json!({"tool":[next,FILE]}));
            assert_eq!(ok(execute(server, &plan))["state"], "done");
            let mut proved = observation.verify(&core).unwrap().unwrap();
            assert_eq!(proved.len(), 1);
            assert!(
                note(proved.remove(&repo_name("tool")).unwrap())
                    .contains("x-strata-changed-paths: 1\n")
            );

            let row = core.store.publish_record(id).unwrap().unwrap();
            let original = row.outcome.unwrap();
            for (key, value) in [
                ("repo", json!("elsewhere")),
                ("commit", json!("f".repeat(40))),
                ("paths", json!(["src/unrelated.ts"])),
                ("stopped", json!("Dropped")),
                ("push", json!({"kind":"Unknown"})),
                ("push", Value::Null),
            ] {
                let mut bad = original.clone();
                bad[key] = value;
                assert!(core.store.set_publish_outcome(id, row.phase, &bad).unwrap());
                assert!(observation.verify(&core).is_err(), "{key}");
            }
            assert!(
                core.store
                    .set_publish_outcome(id, row.phase, &original)
                    .unwrap()
            );
            let resolved = observation.dir.join("flow/resolved.json");
            let mut frozen: Value = serde_json::from_slice(&fs::read(&resolved).unwrap()).unwrap();
            frozen["strict_publish"]["paths"]["tool"] = json!([next]);
            fs::write(resolved, serde_json::to_vec(&frozen).unwrap()).unwrap();
            assert!(observation.verify(&core).is_err());
            assert!(!core.store.root().join("memory").exists());
        });
    }

    #[test]
    fn a_changed_binding_root_or_checkout_discards_the_entire_observation() {
        let fx = Dfx::with(&["front", "tool"]);
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let repos = ["front", "tool"];
            let s = new_only(server, &repos);
            for name in repos {
                write(&core, &s, name, "new\n");
            }
            let plan = prepare(server, &core, &s, &repos);
            let mut observation =
                Observation::new(&core, &s, &plan, json!({"front":[FILE],"tool":[FILE]}));
            assert_eq!(ok(execute(server, &plan))["state"], "done");
            assert_eq!(observation.verify(&core).unwrap().unwrap().len(), 2);
            let name = repo_name("tool");
            let binding = observation.bindings.remove(&name).unwrap();
            assert!(observation.verify(&core).is_err());
            observation.bindings.insert(
                name.clone(),
                observation.bindings[&repo_name("front")].clone(),
            );
            let err = observation.verify(&core).unwrap_err();
            assert_eq!(err.detail, Some(json!({"reason":"memory_identity"})));
            observation.bindings.insert(name, binding);
            let real = std::mem::replace(&mut observation.root, File::open(&fx.sb.root).unwrap());
            assert_eq!(observation.verify(&core).unwrap_err().code, Code::Drift);
            observation.root = real;
            let git_dir = fx.main("tool").join(".git");
            fs::rename(&git_dir, fx.sb.path("saved-git")).unwrap();
            fx.sb.git(&fx.main("tool"), &["init", "-q"]);
            assert_eq!(observation.verify(&core).unwrap_err().code, Code::Drift);
            assert!(!core.store.root().join("memory").exists());
        });
    }

    #[test]
    fn the_first_store_read_holds_no_handoff_locks_and_reload_discards_its_result() {
        let mut fx = Dfx::new();
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "new\n");
            let plan = prepare(server, &core, &s, &["tool"]);
            let observation = Observation::new(&core, &s, &plan, json!({"tool":[FILE]}));
            assert_eq!(ok(execute(server, &plan))["state"], "done");
            let front = fx.sb.init_project("front");
            fx.sb.bare_origin(&front);
            fx.config
                .repos
                .insert(repo_name("front"), fx.sb.config(&front));
            fx.write_config();
            let locks = ["flow/run.lock", ".lock"]
                .map(|name| File::open(observation.dir.join(name)).unwrap());
            core.store.arm(strata_store::Seam::PauseInRead);
            std::thread::scope(|scope| {
                let reader = scope.spawn(|| observation.verify(&core));
                core.store.wait_paused();
                // A sibling's child can briefly inherit the snapshot's shared
                // locks. Keep the reader paused throughout both exclusive takes
                // so a lock held by the reader itself still fails this check.
                let deadline = Instant::now() + Duration::from_secs(3);
                let free = locks.iter().try_for_each(|lock| {
                    loop {
                        match lock.try_lock() {
                            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            result => break result,
                        }
                    }
                });
                let report = core.reload_for_test();
                core.store.release();
                free.expect("handoff locks must be free during the first store read");
                assert_eq!(report.outcome, "applied");
                let err = reader.join().unwrap().unwrap_err();
                assert_eq!(err.detail, Some(json!({"reason":"memory_changed"})));
            });
            // Release our test locks even if a sibling is mid-spawn and
            // still has copies of the descriptors.
            for lock in locks {
                lock.unlock().unwrap();
            }
            assert_eq!(observation.verify(&core).unwrap().unwrap().len(), 1);
        });
    }

    #[test]
    fn a_publish_row_changed_after_the_first_read_invalidates_the_result() {
        let fx = Dfx::new();
        let edit = Arc::new(Mutex::new(None::<Box<dyn FnOnce() + Send>>));
        let hook = edit.clone();
        let core = Arc::new(observe_opens(&fx, fx.confirmer(vec![]).0, move |_| {
            if let Some(edit) = hook.lock().unwrap().take() {
                edit();
            }
        }));
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "new\n");
            let plan = prepare(server, &core, &s, &["tool"]);
            let observation = Observation::new(&core, &s, &plan, json!({"tool":[FILE]}));
            let out = ok(execute(server, &plan));
            let id = out["published"][0]["id"].as_u64().unwrap();
            let row = core.store.publish_record(id).unwrap().unwrap();
            let mut changed = row.outcome.unwrap();
            changed["push"] = Value::Null;
            // Reopening the checkout falls between gathering the rows and
            // deciding what the saved progress means.
            let writer = Arc::downgrade(&core);
            *edit.lock().unwrap() = Some(Box::new(move || {
                assert!(
                    writer
                        .upgrade()
                        .unwrap()
                        .store
                        .set_publish_outcome(id, row.phase, &changed)
                        .unwrap()
                );
            }));
            let err = observation.verify(&core).unwrap_err();
            assert_eq!(err.detail, Some(json!({"reason":"memory_changed"})));
            assert!(!core.store.root().join("memory").exists());
        });
    }
}
