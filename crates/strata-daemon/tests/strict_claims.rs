//! What a daemon makes of a plan's run that died, lost its answer or stopped
//! halfway (daemon.md, "Strict publish plans"). How a claim is settled is
//! tested in strata-publish; here it is what a restart, the next call and the
//! close of the sessions see of it.

#[path = "support/plans.rs"]
mod plans;
mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use plans::*;
use serde_json::{Value, json};
use strata_daemon::handlers::{Server, catch_up_pass};
use strata_daemon::startup::{Core, Daemon};
use strata_publish::seams::{self, FailPoint};
use strata_publish::selection::selects;
use strata_store::{PendingSource, SESSION_IDLE};
use strata_types::{Batch, PlanId, PlanRepoResult, PlanStep, PlanSteps, ReleaseGroup, SessionId};
use support::close::{self, new_only, opted_in};
use support::snap::{call, ok, refused, with_server, write};
use support::*;

/// A plan of `tool`, whose run dies when it gets to `at`. The handler goes with
/// it; the daemon lives on until the test ends it.
fn die(core: &Core, server: &Server<'_, '_>, at: FailPoint) -> Value {
    die_with(core, server, &new_only(server, &["tool"]), at)
}

/// The same for an edit of `s`.
fn die_with(core: &Core, server: &Server<'_, '_>, s: &SessionId, at: FailPoint) -> Value {
    write(core, s, "tool", "planned\n");
    let plan = prepare(server, core, s, &["tool"]);
    seams::crash_once(&core.gits[&repo_name("tool")], at);
    let died = execute(server, &plan);
    assert_eq!(refused(&died), ("Unknown", "handler_panicked"), "{at:?}");
    assert_eq!(status(server, &plan)["state"], "unknown");
    plan
}

/// `execution` of the plan's first repo.
fn execution(server: &Server<'_, '_>, plan: &Value) -> Value {
    status(server, plan)["repos"][0]["execution"].clone()
}

/// The session of the plan's one batch.
fn session_of(plan: &Value) -> SessionId {
    let s = &plan["repos"][0]["batches"][0]["session"];
    serde_json::from_value(s.clone()).unwrap()
}

/// `repo` in the `already_published` of a success.
fn already(reply: &Value, repo: &str) -> Value {
    let all = reply["already_published"].as_array().unwrap();
    let mut own = all.iter().filter(|e| e["repo"] == repo);
    let entry = own.next().unwrap_or_else(|| panic!("{reply:#}"));
    assert!(own.next().is_none(), "one entry per repo: {reply:#}");
    entry.clone()
}

/// A process that stands in a workspace. The daemon does not move it from
/// under that process.
struct Shell(Child);

impl Shell {
    fn standing_in(dir: &Path) -> Shell {
        let mut sleep = Command::new("/bin/sleep");
        sleep.arg("600").current_dir(dir).stdin(Stdio::null());
        Shell(sleep.spawn().unwrap())
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `tool` with a commit of `s` that a dying run never sent. `other` published a
/// file before, and `third` has the same content without a publish of its own.
/// A process stands in the workspaces of both, so they stay where they are; `s`
/// has followed its commit.
struct Unsent {
    s: SessionId,
    other: SessionId,
    third: SessionId,
    shells: Vec<Shell>,
}

const OTHER: &str = "src/other.ts";
const FIRST: &str = "src/first.ts";

impl Unsent {
    fn new(core: &Core, d: &Daemon<'_>, server: &Server<'_, '_>) -> Unsent {
        let [s, other, third] = [(); 3].map(|_| new_only(server, &["tool"]));
        let stand = |s| Shell::standing_in(&ws(core, s, "tool"));
        let shells = [&other, &third].map(stand).into();
        let put = |s: &SessionId, file: &str| {
            std::fs::write(ws(core, s, "tool").join(file), "sent\n").unwrap();
        };
        put(&third, OTHER);
        for (s, file) in [(&other, OTHER), (&s, FIRST)] {
            put(s, file);
            ok(close::publish(server, core, s, "tool", &[file]));
        }
        let plan = die_with(core, server, &s, FailPoint::BeforePush);
        ok(execute(server, &plan));
        catch_up(d);
        assert_eq!(execution(server, &plan)["steps"]["rebase"], "done");
        Unsent {
            s,
            other,
            third,
            shells,
        }
    }

    /// The file of the commit, and the one that `with` has.
    fn beside(&self, core: &Core, with: &SessionId) -> ReleaseGroup {
        group(vec![of(core, &self.s, &[FILE]), of(core, with, &[OTHER])])
    }
}

/// `paths` of `s` in `tool`, from a checkpoint taken now.
fn of(core: &Core, s: &SessionId, paths: &[&str]) -> Batch {
    batch(s, "tool", checkpoint(core, s, "tool").id, paths)
}

fn catch_up(d: &Daemon<'_>) {
    catch_up_pass(d, SystemTime::now() + Duration::from_secs(3600));
}

/// What `publish` says of `tool` when `group` has nothing new there.
fn found(server: &Server<'_, '_>, group: &ReleaseGroup) -> Value {
    let ask = json!({ "group": group, "shown": {} });
    let out = ok(call(server, "publish", ask));
    assert_eq!(out["published"], json!([]), "{out:#}");
    already(&out, "tool")
}

/// How many pushes git has sent from `repo` since the last question.
fn sent(core: &Core, repo: &str) -> usize {
    let calls = core.gits[&repo_name(repo)].take_git_calls();
    let pushes = calls.iter().filter(|c| c.args.iter().any(|a| a == "push"));
    pushes.count()
}

/// The commits of `repo`'s origin past the fixture's first one.
fn landed(fx: &Dfx, repo: &str) -> usize {
    let dir = fx.sb.path(&format!("{repo}-origin.git"));
    let log = fx.sb.git(&dir, &["log", "--format=%H", "main"]);
    log.lines().count() - 1
}

/// The entry of a commit whose push never went out. A repo that does not push
/// has no push in its entry either, and nothing is missing there.
fn unsent(entry: &Value) {
    let told = (&entry["push"], &entry["stopped"]);
    assert_eq!(told, (&Value::Null, &json!("Interrupted")), "{entry:#}");
}

#[test]
fn a_commit_outlives_the_daemon_that_made_it() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let mut plan = Value::Null;
    with_server(&core, |_, _, server| {
        plan = die(&core, server, FailPoint::AfterRefs);
    });
    core.close().unwrap();

    for start in 0..2 {
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let left = execution(server, &plan);
            assert_eq!(left["state"], "committed_not_pushed", "{left:#}");
            assert_eq!(
                (&left["attempts"], &left["stopped"]),
                (&json!(1), &json!("Interrupted"))
            );
            assert_eq!(left["push"], Value::Null);
            let steps = &left["steps"];
            assert_eq!(
                (&steps["commit"], &steps["ref"], &steps["push"]),
                (&json!("done"), &json!("done"), &json!("not_started"))
            );
            assert_eq!(status(server, &plan), status(server, &plan));

            // Asking again answers with the commit, and pushes nothing.
            sent(&core, "tool");
            let again = ok(execute(server, &plan));
            assert_eq!(
                (&again["published"], &again["state"]),
                (&json!([]), &json!("partial"))
            );
            let entry = &again["already_published"][0];
            assert_eq!(entry["commit"], left["commit"]);
            unsent(entry);
            assert_eq!((sent(&core, "tool"), landed(&fx, "tool")), (0, 0));

            if start == 1 {
                ok(call(server, "push", json!({ "repo": "tool" })));
                assert_eq!(states(server, &plan), ["pushed"]);
                assert_eq!(status(server, &plan)["state"], "done");
            }
        });
        core.close().unwrap();
    }
    assert_eq!(landed(&fx, "tool"), 1);
}

#[test]
fn whoever_finds_a_commit_is_told_that_it_was_never_sent() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let plan = die(&core, server, FailPoint::BeforePush);
        let s = session_of(&plan);
        ok(execute(server, &plan));

        // An ordinary publish of the same content finds it on the chain.
        let same = |server: &Server<'_, '_>| {
            let out = ok(publish(server, &core, &s, "tool"));
            assert_eq!(out["published"], json!([]), "{out:#}");
            already(&out, "tool")
        };
        unsent(&same(server));
        // So does whoever wants to review it once more,
        let nothing = prepare(server, &core, &s, &["tool"]);
        assert_eq!(nothing["plan_id"], Value::Null, "{nothing:#}");
        unsent(&nothing["landed"][0]);
        // and a plan that asks for it beside something new.
        let front = new_only(server, &["front"]);
        write(&core, &front, "front", "planned\n");
        let next = plan_of(&core, server, &[front, s.clone()]);
        let of_plan = |server: &Server<'_, '_>| status(server, &next)["landed"][0].clone();
        assert_eq!(next["landed"][0], of_plan(server));
        unsent(&of_plan(server));
        let of_run = |server: &Server<'_, '_>| already(&ok(execute(server, &next)), "tool");
        unsent(&of_run(server));

        ok(call(server, "push", json!({ "repo": "tool" })));
        for entry in [same(server), of_plan(server), of_run(server)] {
            assert_eq!(entry["push"], json!({ "kind": "Pushed" }), "{entry:#}");
            assert_eq!(entry["landed_later"], true);
            assert!(entry.get("stopped").is_none(), "{entry:#}");
        }
    });
}

#[test]
fn what_a_plan_saw_at_origin_is_not_called_unsent() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let plan = die(&core, server, FailPoint::BeforePush);
        ok(execute(server, &plan));
        ok(call(server, "push", json!({ "repo": "tool" })));
        let front = new_only(server, &["front"]);
        write(&core, &front, "front", "planned\n");
        let next = plan_of(&core, server, &[front, session_of(&plan)]);

        // origin loses the commit again, and the daemon gets to see that.
        let origin = fx.sb.path("tool-origin.git");
        fx.sb
            .git(&origin, &["update-ref", "refs/heads/main", "main~1"]);
        core.gits[&repo_name("tool")]
            .fetch("origin", "main")
            .unwrap();
        let entry = already(&ok(execute(server, &next)), "tool");
        assert_eq!(entry["push"], json!({ "kind": "Pushed" }), "{entry:#}");
        assert!(entry.get("stopped").is_none(), "{entry:#}");
    });
}

/// One entry stands for a repo, whatever was asked for in it.
#[test]
fn a_commit_that_was_never_sent_does_not_hide_behind_another() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let mut left = Unsent::new(&core, d, server);
        // The file of `other` still differs from its old base, so it goes to
        // the merge, which finds nothing to commit.
        let still = of(&core, &left.other, &[OTHER]);
        let picked = core.store.checkpoint(&left.other, still.checkpoint);
        assert!(selects(&picked.unwrap(), &still.paths[0]));
        unsent(&found(server, &left.beside(&core, &left.other)));

        left.shells.clear();
        catch_up(d);
        unsent(&found(server, &left.beside(&core, &left.other)));
        let own = of(&core, &left.s, &[FIRST, FILE]);
        unsent(&found(server, &group(vec![own.clone()])));

        let front = new_only(server, &["front"]);
        write(&core, &front, "front", "planned\n");
        let mut all = request(&core, &front, &["front"]);
        all.batches.push(own);
        let next = ok(call(server, "publish_prepare", json!({ "group": all })));
        unsent(&already(&ok(execute(server, &next)), "tool"));
    });
}

/// Nor behind content that only the publish of another session explains.
#[test]
fn a_commit_that_was_never_sent_is_named_beside_content_without_a_publish() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let left = Unsent::new(&core, d, server);
        let mixed = left.beside(&core, &left.third);
        // A plan has no proof that the second file is where it belongs.
        let reply = call(server, "publish_prepare", json!({ "group": mixed }));
        let error = &reply["error"];
        assert_eq!(error["code"], "NoCommit", "{reply:#}");
        unsent(&error["detail"]["already_published"][0]);
        unsent(&found(server, &mixed));

        ok(call(server, "push", json!({ "repo": "tool" })));
        for method in ["publish", "publish_prepare"] {
            let reply = call(server, method, json!({ "group": mixed }));
            let error = &reply["error"];
            assert_eq!(error["code"], "NoCommit", "{reply:#}");
            assert!(error["detail"].get("already_published").is_none());
        }
    });
}

/// Nothing here knows of a push by hand before the next fetch.
#[test]
fn a_commit_that_was_pushed_by_hand_is_not_called_unsent() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let left = Unsent::new(&core, d, server);
        let chain = "refs/strata/publish/main:refs/heads/main";
        fx.sb
            .git(&fx.main("tool"), &["push", "-q", "origin", chain]);
        let entry = found(server, &left.beside(&core, &left.other));
        assert_eq!(entry["push"], json!({ "kind": "Pushed" }), "{entry:#}");
        assert!(entry.get("stopped").is_none(), "{entry:#}");
    });
}

#[test]
fn a_commit_that_another_publish_pushed_along_finishes_its_plan() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let plan = die(&core, server, FailPoint::BeforePush);
        ok(execute(server, &plan));
        assert_eq!(states(server, &plan), ["committed_not_pushed"]);

        let other = new_only(server, &["tool"]);
        let file = ws(&core, &other, "tool").join("src/other.ts");
        std::fs::write(file, "other\n").unwrap();
        ok(close::publish(
            server,
            &core,
            &other,
            "tool",
            &["src/other.ts"],
        ));
        assert_eq!(claims(&core, &plan)[0].steps.push, PlanStep::Done);
        assert_eq!(states(server, &plan), ["pushed"]);
        assert_eq!(status(server, &plan)["state"], "done");
        assert_eq!(landed(&fx, "tool"), 2);
    });
}

/// What the store has about the runs of `plan`.
fn claims(core: &Core, plan: &Value) -> Vec<PlanRepoResult> {
    let id: PlanId = serde_json::from_value(plan["plan_id"].clone()).unwrap();
    core.store.plan_results(&id).unwrap()
}

/// The claim of the plan's one repo as a run leaves it that dies in the middle.
fn cut_off(core: &Core, plan: &Value, steps: impl Fn(PlanSteps) -> PlanSteps) {
    let was = claims(core, plan).remove(0);
    let next = PlanRepoResult {
        steps: steps(was.steps),
        ..was.clone()
    };
    assert!(core.store.replace_plan_result(&was, &next).unwrap());
}

#[test]
fn a_step_that_nobody_is_at_reads_as_not_started() {
    let mut fx = Dfx::new();
    let ready = fx.sb.path("ready");
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.checks = vec![format!("test -f '{}'", ready.display())];
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let plan = prepare(server, &core, &s, &["tool"]);
        assert_eq!(refused(&execute(server, &plan)).0, "CheckFailed");
        cut_off(&core, &plan, |steps| PlanSteps {
            commit: PlanStep::Running,
            ..steps
        });
        let left = execution(server, &plan);
        assert_eq!(left["state"], "not_started");
        assert_eq!(left["steps"]["commit"], "not_started", "{left:#}");

        std::fs::write(&ready, "").unwrap();
        ok(execute(server, &plan));
        // The sessions are still here, so their close did not end.
        cut_off(&core, &plan, |steps| PlanSteps {
            auto_close: PlanStep::Running,
            ..steps
        });
        let left = execution(server, &plan);
        assert_eq!(left["state"], "pushed");
        assert_eq!(left["steps"]["auto_close"], "not_started", "{left:#}");
    });
}

/// A push replaced the commit of a plan, and the session stands on the copy. From
/// then on it can only wait for a newer main, as long as nobody uses it.
#[test]
fn a_session_that_only_follows_main_does_not_wait_for_its_plan() {
    let mut fx = Dfx::new();
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.publish.push = false;
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        let plan = prepare(server, &core, &s, &["tool"]);
        let rebase = || execution(server, &plan)["steps"]["rebase"].clone();
        let row = || {
            let row = core.store.rebase_pending_of(&s, &repo_name("tool"));
            row.unwrap().map(|row| (row.source, row.reason))
        };
        // The session is not moved while somebody stands in it.
        let shell = close::Shell::standing_in(&ws(&core, &s, "tool"));
        ok(execute(server, &plan));
        drop(shell);
        assert_eq!(rebase(), "waiting");

        land(&fx, &core, "tool", "one", "theirs\n");
        let pushed = ok(call(server, "push", json!({ "repo": "tool" })));
        assert_eq!(pushed["replayed"]["commits"], 1, "{pushed:#}");
        assert_eq!((rebase(), row()), (json!("done"), None));

        land(&fx, &core, "tool", "two", "theirs\n");
        core.usage.later(strata_daemon::IN_USE_FOR);
        catch_up(d);
        let behind = Some((PendingSource::Main, SESSION_IDLE.to_owned()));
        assert_eq!((rebase(), row()), (json!("done"), behind));
    });
}

#[test]
fn a_run_that_died_before_it_delivered_anything_runs_again() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let mut plan = Value::Null;
    with_server(&core, |_, _, server| {
        plan = die(&core, server, FailPoint::BeforeRefs);
    });
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let now = status(server, &plan);
        let left = &now["repos"][0]["execution"];
        assert_eq!(
            (&now["state"], &now["validity"]["ok"]),
            (&json!("not_started"), &json!(true)),
            "{now:#}"
        );
        assert_eq!(
            (&left["commit"], &left["stopped"]),
            (&Value::Null, &json!("Interrupted"))
        );
        let out = ok(execute(server, &plan));
        let done = execution(server, &plan);
        assert_eq!(
            (&done["state"], &done["attempts"]),
            (&json!("pushed"), &json!(2))
        );
        assert_eq!(done["commit"], out["published"][0]["commit"]);
        assert_eq!(landed(&fx, "tool"), 1);
    });
}

#[test]
fn the_next_call_settles_what_a_dead_one_left_in_a_living_daemon() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let plan = die(&core, server, FailPoint::AfterPush);
        let out = ok(execute(server, &plan));
        assert_eq!(
            (&out["published"], &out["state"]),
            (&json!([]), &json!("done"))
        );
        assert_eq!(
            out["already_published"][0]["commit"],
            json!(origin(&fx, "tool"))
        );
        assert_eq!(landed(&fx, "tool"), 1);
    });
}

/// `front` hears nothing of its push in time, and its origin does not take it.
fn lose_the_answer(fx: &Dfx, core: &Core, run: impl FnOnce() -> Value) -> Value {
    let started = Instant::now();
    let git = &core.gits[&repo_name("front")];
    on_push(fx, "front", "sleep 2\nexit 1");
    seams::set_push_timeout(git, Some(Duration::from_millis(300)));
    let reply = run();
    seams::set_push_timeout(git, None);
    std::thread::sleep(Duration::from_secs(3).saturating_sub(started.elapsed()));
    on_push(fx, "front", "exit 0");
    reply
}

#[test]
fn a_push_without_an_answer_stops_the_plan_until_origin_tells() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    let mut plan = Value::Null;
    let unknown = |core: &Core, server: &Server<'_, '_>, plan: &Value| {
        assert_eq!(states(server, plan), ["unknown", "not_started"]);
        let now = status(server, plan);
        assert_eq!(
            (&now["state"], &now["validity"]),
            (&json!("unknown"), &Value::Null)
        );
        sent(core, "front");
        let reply = execute(server, plan);
        assert_eq!(refused(&reply), ("Unknown", "plan_unknown"), "{reply:#}");
        assert_eq!(reply["error"]["detail"]["repo"], "front");
        assert_eq!((sent(core, "front"), sent(core, "tool")), (0, 0));
        assert_eq!((landed(&fx, "front"), landed(&fx, "tool")), (0, 0));
    };
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["front", "tool"]);
        write(&core, &s, "front", "planned\n");
        write(&core, &s, "tool", "planned\n");
        plan = prepare(server, &core, &s, &["front", "tool"]);
        let lost = lose_the_answer(&fx, &core, || execute(server, &plan));
        assert_eq!(refused(&lost), ("Unknown", "push_unknown"), "{lost:#}");
        unknown(&core, server, &plan);
    });
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        unknown(&core, server, &plan);
        // A person pushes the chain: that is an answer, and the rest may run.
        ok(call(server, "push", json!({ "repo": "front" })));
        assert_eq!(states(server, &plan), ["pushed", "not_started"]);
        let out = ok(execute(server, &plan));
        assert_eq!(out["published"][0]["repo"], "tool");
        assert_eq!(out["state"], "done");
        assert_eq!((landed(&fx, "front"), landed(&fx, "tool")), (1, 1));
    });
}

/// Someone else's commit of `file` lands on `repo`'s origin, and the daemon gets
/// to see it.
fn land(fx: &Dfx, core: &Core, repo: &str, file: &str, content: &str) {
    let scratch = fx.sb.path(&format!("land-{repo}"));
    let dir = fx.sb.path(&format!("{repo}-origin.git"));
    let (dir, to) = (dir.to_str().unwrap(), scratch.to_str().unwrap());
    if !scratch.exists() {
        fx.sb.git(&fx.sb.root, &["clone", "-q", dir, to]);
    }
    fx.sb
        .git(&scratch, &["pull", "-q", "--ff-only", "origin", "main"]);
    let files = [(file, content.as_bytes())];
    fx.sb.commit(&scratch, &files, "theirs");
    fx.sb.git(&scratch, &["push", "-q", "origin", "HEAD:main"]);
    core.gits[&repo_name(repo)].fetch("origin", "main").unwrap();
}

/// origin has gone on without the commit whose push nobody answered, and a
/// human takes it off the chain. That is an answer too.
#[test]
fn a_dropped_commit_neither_stops_its_plan_nor_holds_its_session() {
    let fx = opted_in(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let sessions = [new_only(server, &["front"]), new_only(server, &["tool"])];
        write(&core, &sessions[0], "front", "planned\n");
        write(&core, &sessions[1], "tool", "planned\n");
        let plan = plan_of(&core, server, &sessions);
        let lost = lose_the_answer(&fx, &core, || execute(server, &plan));
        assert_eq!(refused(&lost), ("Unknown", "push_unknown"), "{lost:#}");
        assert_eq!(states(server, &plan), ["unknown", "not_started"]);

        land(&fx, &core, "front", "README", "theirs\n");
        let drop = json!({ "repo": "front", "choice": "AcceptOriginDrop" });
        ok(call(server, "chain_resolve", drop));
        assert_eq!(states(server, &plan), ["rejected", "not_started"]);
        let left = execution(server, &plan);
        assert_eq!(left["stopped"], "Dropped", "{left:#}");
        assert_eq!(left["push"]["kind"], "Refused", "{left:#}");

        // The other repo goes on, and nothing is sent or committed for this one.
        sent(&core, "front");
        let out = ok(execute(server, &plan));
        assert_eq!(out["published"][0]["repo"], "tool", "{out:#}");
        assert_eq!(out["state"], "partial", "{out:#}");
        let dropped = already(&out, "front");
        assert_eq!(dropped["push"]["kind"], "Refused", "{dropped:#}");
        assert_eq!((sent(&core, "front"), landed(&fx, "tool")), (0, 1));

        // No push is to come for it: the way on is a new plan, and auto-close
        // does not wait for one.
        assert_eq!(dropped["stopped"], "Dropped", "{dropped:#}");
        let from = format!("'{}:front:{FILE}'", sessions[0]);
        let fix = format!("git-strata publish --prepare --from {from}");
        assert_eq!(dropped["fix"], fix, "{dropped:#}");
        let open = &out["auto_close"]["sessions"][sessions[0].as_str()];
        let reasons = open["reasons"].as_array().unwrap();
        assert!(!reasons.contains(&json!("push_refused")), "{open:#}");

        // Nothing of the plan is left, so its session may go.
        let closed = judged(&core, server, &sessions[0], "front");
        assert_eq!(closed["closed"], true, "{closed:#}");

        // Somebody brings the commit to origin after all, and it is not dropped.
        pick(&fx, &core, "front", left["commit"].as_str().unwrap());
        let now = execution(server, &plan);
        let told = (&now["state"], &now["push"]["kind"], &now["stopped"]);
        let want = (&json!("pushed"), &json!("Pushed"), &Value::Null);
        assert_eq!(told, want, "{now:#}");
    });
}

/// `commit` of `repo` lands on origin as a copy with the same message, made in
/// the clone that [`land`] left.
fn pick(fx: &Dfx, core: &Core, repo: &str, commit: &str) {
    let clone = fx.sb.path(&format!("land-{repo}"));
    let show = ["log", "-1", "--format=%B", commit];
    let message = fx.sb.git(&fx.main(repo), &show);
    fx.sb
        .git(&clone, &["pull", "-q", "--ff-only", "origin", "main"]);
    fx.sb.commit(&clone, &[], &message);
    fx.sb.git(&clone, &["push", "-q", "origin", "HEAD:main"]);
    core.gits[&repo_name(repo)].fetch("origin", "main").unwrap();
}

/// What the command `fix` asks a new plan for.
fn asks_for(fix: &Value) -> BTreeSet<&str> {
    let mut words = fix.as_str().expect("a command").split(" --from ");
    assert_eq!(words.next(), Some("git-strata publish --prepare"), "{fix}");
    words.collect()
}

/// origin refused every push of `front`, and a human then takes its commits off
/// the chain. Each plan that has one of them says that nothing is left to push,
/// and asks for a new plan of what it had there.
#[test]
fn a_refused_commit_that_was_dropped_is_planned_again() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["front", "tool"]);
        write(&core, &s, "front", "planned\n");
        write(&core, &s, "tool", "planned\n");
        std::fs::write(ws(&core, &s, "front").join(FIRST), "planned\n").unwrap();
        let plan = |parts: &[(&str, &[&str])]| {
            let part = |(repo, paths): &(&str, &[&str])| {
                batch(&s, repo, checkpoint(&core, &s, repo).id, paths)
            };
            let ask = json!({ "group": group(parts.iter().map(part).collect()) });
            ok(call(server, "publish_prepare", ask))
        };
        let both: [(&str, &[&str]); 2] = [("front", &[FILE, FIRST]), ("tool", &[FILE])];

        refuse_pushes(&fx, "front", true);
        let below = plan(&[("front", &[FILE])]);
        refused(&execute(server, &below));
        assert_eq!(states(server, &below), ["rejected"]);
        // This one adds a commit to it, and stops there.
        let above = plan(&both);
        refused(&execute(server, &above));
        assert_eq!(states(server, &above), ["rejected", "not_started"]);
        // This one finds the two, and publishes the rest.
        let beside = plan(&both);
        let out = ok(execute(server, &beside));
        assert_eq!(out["published"][0]["repo"], "tool", "{out:#}");
        assert_eq!(already(&out, "front")["stopped"], Value::Null, "{out:#}");
        refuse_pushes(&fx, "front", false);

        land(&fx, &core, "front", "README", "theirs\n");
        let drop = json!({ "repo": "front", "choice": "AcceptOriginDrop" });
        ok(call(server, "chain_resolve", drop));
        let [file, first, tool] = [("front", FILE), ("front", FIRST), ("tool", FILE)]
            .map(|(repo, path)| format!("'{s}:{repo}:{path}'"));
        let dropped = |entry: &Value, lost: &[&str]| {
            assert_eq!(entry["stopped"], "Dropped", "{entry:#}");
            assert_eq!(asks_for(&entry["fix"]), lost.iter().copied().collect());
        };
        sent(&core, "front");
        dropped(&already(&ok(execute(server, &below)), "front"), &[&file]);
        dropped(
            &already(&ok(execute(server, &beside)), "front"),
            &[&file, &first],
        );
        assert_eq!(execution(server, &below)["stopped"], "Dropped");
        let found = &status(server, &beside)["landed"];
        let stopped = found.as_array().unwrap().iter().map(|l| &l["stopped"]);
        assert_eq!(stopped.collect::<Vec<_>>(), ["Dropped"; 2], "{found:#}");
        // `tool` has moved on since `above` was made: a new plan has both.
        let moved = execute(server, &above);
        assert_eq!(
            refused(&moved),
            ("HeadMoved", "plan_target_moved"),
            "{moved:#}"
        );
        let detail = &moved["error"]["detail"];
        let want = [&file, &first, &tool].map(String::as_str);
        assert_eq!(asks_for(&detail["fix"]), want.into(), "{detail:#}");
        dropped(&detail["already_published"][0], &[&file, &first]);
        assert_eq!(sent(&core, "front"), 0);

        // The session still has all of it.
        let again = plan(&both[..1]);
        assert_eq!(again["repos"][0]["diff_total"], 2, "{again:#}");
        ok(execute(server, &again));
        assert_eq!(landed(&fx, "front"), 2);
    });
}

/// The same, but a human brought the content of the commit to origin some other
/// way first. The checks of `tool` read `front` as main has it, and that is what
/// the plan put there.
#[test]
fn a_dropped_commit_does_not_stop_the_checks_that_read_its_repo() {
    let mut fx = opted_in(&["front", "tool"]);
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.checks = vec![format!("grep -qx planned ../front/{FILE}")];
    tool.check_siblings = vec![repo_name("front")];
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let sessions = [new_only(server, &["front"]), new_only(server, &["tool"])];
        write(&core, &sessions[0], "front", "planned\n");
        write(&core, &sessions[1], "tool", "planned\n");
        let plan = plan_of(&core, server, &sessions);
        refuse_pushes(&fx, "front", true);
        refused(&execute(server, &plan));
        refuse_pushes(&fx, "front", false);

        land(&fx, &core, "front", FILE, "planned\n");
        let drop = json!({ "repo": "front", "choice": "AcceptOriginDrop" });
        ok(call(server, "chain_resolve", drop));
        assert_eq!(states(server, &plan), ["rejected", "not_started"]);
        let valid = &status(server, &plan)["validity"];
        assert_eq!(valid["ok"], true, "{valid:#}");
        let out = ok(execute(server, &plan));
        assert_eq!(out["published"][0]["checks_ran"], 1, "{out:#}");
        assert_eq!(already(&out, "front")["stopped"], "Dropped", "{out:#}");
        assert_eq!((landed(&fx, "front"), landed(&fx, "tool")), (1, 1));
    });
}

/// `front` from one session and `tool` from another, in one plan. `tool`'s
/// check passes once the file `ready` is there.
fn two_sessions() -> (Dfx, std::path::PathBuf) {
    let mut fx = opted_in(&["front", "tool"]);
    let ready = fx.sb.path("ready");
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.checks = vec![format!("test -f '{}'", ready.display())];
    fx.write_config();
    (fx, ready)
}

/// `front` from the first session and `tool` from the second.
fn plan_of(core: &Core, server: &Server<'_, '_>, [front, tool]: &[SessionId; 2]) -> Value {
    let parts = [(front, "front"), (tool, "tool")];
    let batches = parts.map(|(s, repo)| request(core, s, &[repo]).batches.remove(0));
    let ask = json!({ "group": group(batches.to_vec()) });
    ok(call(server, "publish_prepare", ask))
}

/// The two sessions, and the plan after a run that stopped at `tool`.
fn stopped_halfway(core: &Core, server: &Server<'_, '_>) -> ([SessionId; 2], Value) {
    let sessions = [("front", "planned\n"), ("tool", "planned\n")].map(|(repo, content)| {
        let s = new_only(server, &[repo]);
        write(core, &s, repo, content);
        s
    });
    let plan = plan_of(core, server, &sessions);
    let reply = execute(server, &plan);
    assert_eq!(refused(&reply).0, "CheckFailed", "{reply:#}");
    assert_eq!(states(server, &plan), ["pushed", "not_started"]);
    (sessions, plan)
}

/// `s` publishes something else of `repo`; its entry in `auto_close`.
fn judged(core: &Core, server: &Server<'_, '_>, s: &SessionId, repo: &str) -> Value {
    write(core, s, repo, "and more\n");
    let out = ok(publish(server, core, s, repo));
    out["auto_close"]["sessions"][s.as_str()].clone()
}

#[test]
fn a_session_stays_open_while_its_plan_has_work_left() {
    let (fx, ready) = two_sessions();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let ([front, tool], plan) = stopped_halfway(&core, server);
        // All that `front` has is on main, and the plan still needs it.
        let kept = judged(&core, server, &front, "front");
        assert_eq!(kept["closed"], false, "{kept:#}");
        assert_eq!(kept["reasons"], json!(["plan_pending"]));
        let detail = &kept["detail"];
        assert_eq!(detail["plan"], plan["plan_id"]);
        assert_eq!(
            (&detail["repos"], &detail["state"]),
            (&json!(["tool"]), &json!("not_started"))
        );
        assert_eq!(detail["plans"].as_array().unwrap().len(), 1);

        std::fs::write(&ready, "").unwrap();
        let out = ok(execute(server, &plan));
        assert_eq!(
            (&out["state"], &out["closed"]),
            (&json!("done"), &json!(true))
        );
        for s in [&front, &tool] {
            assert_eq!(out["auto_close"]["sessions"][s.as_str()]["closed"], true);
        }
        let after = status(server, &plan);
        for repo in after["repos"].as_array().unwrap() {
            assert_eq!(repo["execution"]["steps"]["auto_close"], "done", "{repo:#}");
        }
        // Asked for once more, with its sessions gone: the same result.
        let again = ok(execute(server, &plan));
        assert_eq!(
            (&again["published"], &again["state"]),
            (&json!([]), &json!("done"))
        );
        assert_eq!(status(server, &plan), after);
    });
}

#[test]
fn a_plan_that_cannot_go_on_lets_its_sessions_go() {
    let (fx, _) = two_sessions();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let ([front, tool], plan) = stopped_halfway(&core, server);
        write(&core, &tool, "tool", "edited since\n");
        assert_eq!(status(server, &plan)["validity"]["ok"], false);
        let closed = judged(&core, server, &front, "front");
        assert_eq!(closed["closed"], true, "{closed:#}");
    });
}

/// `front`'s part had landed before, so the plan has nothing to do there. It
/// was asked for all the same, and a new plan would ask for it again.
#[test]
fn a_plan_nobody_has_run_yet_holds_every_session_it_names() {
    let mut fx = opted_in(&["front", "tool"]);
    // The workspace goes on showing what it published.
    let front = fx.config.repos.get_mut(&repo_name("front")).unwrap();
    front.rebase.quiet_secs = 3600;
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let sessions = [new_only(server, &["front"]), new_only(server, &["tool"])];
        let front = &sessions[0];
        // Something unpublished keeps the session open for now.
        let other = ws(&core, front, "front").join("src/other.ts");
        std::fs::write(other, "more\n").unwrap();
        write(&core, front, "front", "landed\n");
        ok(publish(server, &core, front, "front"));
        write(&core, &sessions[1], "tool", "planned\n");
        let plan = plan_of(&core, server, &sessions);
        assert_eq!(plan["landed"][0]["session"], json!(front), "{plan:#}");
        assert_eq!(states(server, &plan), ["not_started"]);

        // Now all of it is on main, and the plan still names the session.
        let out = close::publish(server, &core, front, "front", &["src/other.ts"]);
        let kept = &ok(out)["auto_close"]["sessions"][front.as_str()];
        let reasons = kept["reasons"].as_array().unwrap();
        assert!(reasons.contains(&json!("plan_pending")), "{kept:#}");

        let out = ok(execute(server, &plan));
        let after = out["auto_close"]["sessions"][front.as_str()].to_string();
        assert!(!after.contains("plan_pending"), "{after}");
    });
}

#[test]
fn a_plan_that_another_publish_overtook_holds_nothing() {
    let fx = opted_in(&["tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let s = new_only(server, &["tool"]);
        write(&core, &s, "tool", "planned\n");
        prepare(server, &core, &s, &["tool"]);
        let closed = judged(&core, server, &s, "tool");
        assert_eq!(closed["closed"], true, "{closed:#}");
    });
}

mod memory {
    use super::*;
    use std::collections::BTreeMap;
    use strata_daemon::memory::{Binding, read, retention};
    use strata_flow::runner::CompletedStrict;
    use strata_store::PublishPhase;
    use strata_types::{PublishPlan, RepoName};

    // Supply the typed result of the flow verifier. The strict_plan suite
    // also exercises that verifier with the five documents on disk.
    struct Proof {
        flow: CompletedStrict,
        bindings: BTreeMap<RepoName, Binding>,
    }

    impl Proof {
        fn new(core: &Core, plan: &PublishPlan) -> Self {
            let session = plan.repos[0].batches[0].session.clone();
            let mut repos = json!({});
            let mut paths = BTreeMap::new();
            for r in &plan.repos {
                repos[r.repo.as_str()] = json!({"base_tree":r.target.base_tree,"tree":r.tree});
            }
            for b in plan.request().batches {
                paths.entry(b.repo).or_insert_with(Vec::new).extend(b.paths);
            }
            let bindings = read(core, &session, None, None, |_, b| b.clone())
                .unwrap()
                .into_iter()
                .filter(|(name, _)| paths.contains_key(name))
                .map(|(name, b)| (name, b.unwrap()))
                .collect();
            let flow = CompletedStrict {
                session,
                paths,
                completed_at: SystemTime::now(),
                evidence: serde_json::from_value(json!({
                    "run_id":"r-abcdefgh23","round":1,"scope":"code",
                    "version":{"plan_id":plan.id,"repos":repos,"inputs":"a".repeat(64)}
                }))
                .unwrap(),
            };
            Self { flow, bindings }
        }

        fn of(core: &Core, doc: &Value) -> Self {
            let id = serde_json::from_value(doc["plan_id"].clone()).unwrap();
            Self::new(core, &core.store.publish_plan(&id).unwrap().unwrap())
        }

        fn rejected(&self, core: &Core) {
            let e = core
                .memory_delivery_for_test(&self.flow, &self.bindings)
                .unwrap_err();
            assert_eq!(e.detail, Some(json!({"reason":"memory_evidence_missing"})));
            assert!(!core.store.root().join("memory").exists());
        }

        fn pushed(&self, core: &Core) {
            let all = core
                .memory_delivery_for_test(&self.flow, &self.bindings)
                .unwrap();
            assert!(all.keys().eq(self.flow.paths.keys()));
            for projection in all.into_values() {
                let edition = retention::insert(None, projection).unwrap().unwrap();
                let index = &edition.bundle()["index.md"];
                assert!(
                    std::str::from_utf8(index)
                        .unwrap()
                        .contains("result pushed")
                );
            }
        }
    }

    #[test]
    fn a_refusal_needs_proof_of_later_delivery_even_when_the_claim_advanced() {
        let fx = Dfx::with(&["front", "tool"]);
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let names = ["front", "tool"];
            let s = new_only(server, &names);
            for name in names {
                write(&core, &s, name, "planned\n");
            }
            let plan = prepare(server, &core, &s, &names);
            let proof = Proof::of(&core, &plan);
            let tip = origin(&fx, "tool");
            refuse_pushes(&fx, "tool", true);
            assert_eq!(execute(server, &plan)["ok"], false);
            assert_eq!(states(server, &plan), ["pushed", "rejected"]);
            proof.rejected(&core);
            refuse_pushes(&fx, "tool", false);
            ok(call(server, "push", json!({"repo":"tool"})));
            assert_eq!(claims(&core, &plan)[1].steps.push, PlanStep::Done);
            let id = claims(&core, &plan)[1].publish;
            let row = core.store.publish_record(id).unwrap().unwrap();
            assert_eq!(row.outcome.as_ref().unwrap()["stopped"], "PushRefused");
            let before = core.store.sync_counts();
            sent(&core, "tool");
            proof.pushed(&core);
            assert_eq!(sent(&core, "tool"), 0);
            assert_eq!(core.store.sync_counts(), before);
            assert_eq!(core.store.publish_record(id).unwrap().unwrap(), row);

            // The aggregate still reads done, but the local proof is gone.
            let tracking = strata_gitio::remote_ref("origin", "main");
            fx.sb
                .git(&fx.main("tool"), &["update-ref", &tracking, &tip]);
            assert_eq!(status(server, &plan)["state"], "done");
            proof.rejected(&core);
        });
    }

    #[test]
    fn a_dropped_commit_counts_only_after_a_recorded_replay_reaches_origin() {
        let fx = Dfx::new();
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "planned\n");
            let plan = prepare(server, &core, &s, &["tool"]);
            let proof = Proof::of(&core, &plan);
            refuse_pushes(&fx, "tool", true);
            assert_eq!(execute(server, &plan)["ok"], false);
            refuse_pushes(&fx, "tool", false);
            let commit = claims(&core, &plan)[0].commit.clone().unwrap();
            land(&fx, &core, "tool", "other", "their change\n");
            ok(call(
                server,
                "chain_resolve",
                json!({"repo":"tool","choice":"AcceptOriginDrop"}),
            ));
            assert_eq!(execution(server, &plan)["stopped"], "Dropped");
            proof.rejected(&core);

            pick(&fx, &core, "tool", commit.as_str());
            assert_ne!(origin(&fx, "tool"), commit.as_str());
            assert_eq!(execution(server, &plan)["state"], "pushed");
            proof.pushed(&core);
        });
    }

    #[test]
    fn an_unsent_push_is_not_a_local_only_commit() {
        let fx = Dfx::new();
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let plan = die(&core, server, FailPoint::BeforePush);
            let proof = Proof::of(&core, &plan);
            proof.rejected(&core);
            ok(execute(server, &plan));
            assert_eq!(execution(server, &plan)["stopped"], "Interrupted");
            proof.rejected(&core);
            ok(call(server, "push", json!({"repo":"tool"})));
            proof.pushed(&core);
        });
    }

    #[test]
    fn an_unknown_or_partial_delivery_withholds_every_repo() {
        let fx = Dfx::with(&["front", "tool"]);
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let names = ["front", "tool"];
            let s = new_only(server, &names);
            for repo in names {
                write(&core, &s, repo, "planned\n");
            }
            let plan = prepare(server, &core, &s, &names);
            let proof = Proof::of(&core, &plan);
            let lost = lose_the_answer(&fx, &core, || execute(server, &plan));
            assert_eq!(refused(&lost), ("Unknown", "push_unknown"));
            assert_eq!(states(server, &plan), ["unknown", "not_started"]);
            proof.rejected(&core);
            ok(call(server, "push", json!({"repo":"front"})));
            assert_eq!(states(server, &plan), ["pushed", "not_started"]);
            proof.rejected(&core);
            assert_eq!(ok(execute(server, &plan))["state"], "done");
            proof.pushed(&core);
        });
    }

    #[test]
    fn every_tree_session_selector_and_publish_row_must_agree() {
        let fx = Dfx::with(&["front", "tool"]);
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let names = ["front", "tool"];
            let s = new_only(server, &names);
            for repo in names {
                write(&core, &s, repo, "planned\n");
            }
            let plan = prepare(server, &core, &s, &names);
            let mut proof = Proof::of(&core, &plan);
            assert_eq!(ok(execute(server, &plan))["state"], "done");
            proof.pushed(&core);
            let tool = repo_name("tool");
            let saved = proof.flow.evidence.clone();
            for candidate in [false, true] {
                let version = proof.flow.evidence.version.repos.get_mut(&tool).unwrap();
                if candidate {
                    version.tree = version.base_tree.clone();
                } else {
                    version.base_tree = version.tree.clone();
                }
                proof.rejected(&core);
                proof.flow.evidence = saved.clone();
            }
            proof.flow.evidence.version.repos.remove(&tool);
            proof.rejected(&core);
            proof.flow.evidence = saved;
            let old = proof.flow.paths.insert(tool, rps(&[OTHER])).unwrap();
            proof.rejected(&core);
            proof.flow.paths.insert(repo_name("tool"), old);
            proof.flow.session = new_only(server, &names);
            proof.rejected(&core);
            proof.flow.session = s;

            let id = claims(&core, &plan)[1].publish;
            let row = core.store.publish_record(id).unwrap().unwrap();
            let original = row.outcome.unwrap();
            for (key, value) in [
                ("plan", json!("plan-cccccccc")),
                ("repo", json!("front")),
                ("commit", json!("e".repeat(40))),
                ("commit", Value::Null),
                ("push", Value::Null),
                ("push", json!({"kind":"Unknown"})),
                (
                    "push",
                    json!({"kind":"Refused","message":"private-refusal"}),
                ),
                ("stopped", json!("Dropped")),
                ("stopped", json!("Interrupted")),
                (
                    "recovered",
                    json!({"commit":"done","ref":"done","push":"unknown",
                    "rebase":"done","auto_close":"not_requested"}),
                ),
            ] {
                let mut bad = original.clone();
                bad[key] = value;
                assert!(core.store.set_publish_outcome(id, row.phase, &bad).unwrap());
                assert_eq!(status(server, &plan)["state"], "done");
                proof.rejected(&core);
            }
            assert!(
                core.store
                    .set_publish_outcome(id, row.phase, &original)
                    .unwrap()
            );
            proof.pushed(&core);
        });
    }

    #[test]
    fn expiry_is_not_gc_and_an_unknown_row_is_not_settled_by_a_done_claim() {
        let fx = Dfx::new();
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "delivered\n");
            let doc = prepare(server, &core, &s, &["tool"]);
            let publish = ok(execute(server, &doc))["published"][0].clone();
            let source = claims(&core, &doc).remove(0);
            let store = &core.store;
            // A retained, backdated copy uses the actual pinned trees and
            // commit. Leave the original immutable plan and its claim alone.
            let mut plan = store.publish_plan(&source.plan).unwrap().unwrap();
            plan.id = "plan-abcdefgh".to_owned().try_into().unwrap();
            plan.created -= Duration::from_secs(3600);
            plan.expires = plan.created + Duration::from_secs(120);
            store.record_plan(&plan).unwrap();
            let proof = Proof::new(&core, &plan);
            let group = plan.repos[0].group();
            let id = store
                .claim_plan_repo(&plan.id, &group, None, true, plan.created)
                .unwrap();
            let was = store.plan_results(&plan.id).unwrap().remove(0);
            let finished = PlanRepoResult {
                commit: source.commit,
                steps: source.steps,
                ..was.clone()
            };
            assert!(store.replace_plan_result(&was, &finished).unwrap());
            let outcome = json!({"repo":"tool","plan":plan.id,"commit":publish["commit"],"push":{"kind":"Pushed"}});
            let end = plan.created + Duration::from_secs(30);
            assert!(
                store
                    .set_publish_phase(
                        id,
                        PublishPhase::Running,
                        PublishPhase::Unknown,
                        Some(&outcome),
                        end
                    )
                    .unwrap()
            );
            assert_eq!(status(server, &json!({"plan_id":plan.id}))["state"], "done");
            proof.rejected(&core);
            assert_eq!(
                store.publish_record(id).unwrap().unwrap().phase,
                PublishPhase::Unknown
            );
            assert!(
                store
                    .set_publish_phase(id, PublishPhase::Unknown, PublishPhase::Done, None, end)
                    .unwrap()
            );
            assert!(!store.live_plans(SystemTime::now()).unwrap().contains(&plan));
            proof.pushed(&core);
            assert_eq!(store.gc(Duration::ZERO).unwrap().plans, 1);
            assert!(store.publish_plan(&plan.id).unwrap().is_none());
            assert!(store.plan_results(&plan.id).unwrap().is_empty());
            assert!(store.publish_record(id).unwrap().is_some());
            proof.rejected(&core);
        });
    }

    #[test]
    fn a_local_only_commit_removed_from_the_chain_is_not_still_delivered() {
        let mut fx = Dfx::new();
        fx.config
            .repos
            .get_mut(&repo_name("tool"))
            .unwrap()
            .publish
            .push = false;
        fx.write_config();
        let core = fx.prepare().unwrap();
        with_server(&core, |_, _, server| {
            let s = new_only(server, &["tool"]);
            write(&core, &s, "tool", "local\n");
            let doc = prepare(server, &core, &s, &["tool"]);
            let proof = Proof::of(&core, &doc);
            assert_eq!(ok(execute(server, &doc))["state"], "done");
            let commit = claims(&core, &doc)[0].commit.clone().unwrap();
            let git = &core.gits[&repo_name("tool")];
            git.delete_ref(&strata_publish::chain_ref("main"), &commit)
                .unwrap();
            assert_eq!(states(server, &doc), ["committed"]);
            proof.rejected(&core);
        });
    }
}
