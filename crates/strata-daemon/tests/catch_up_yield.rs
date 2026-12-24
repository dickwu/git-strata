//! A user's publish or sync goes before the daemon's own catch-up moves: one
//! that runs gives way, none starts meanwhile, and what gave way is made later
//! as if it had not been tried. A session is not kept behind for good by that.

#[path = "support/plans.rs"]
mod plans;
mod support;

use std::time::{Duration, Instant, SystemTime};

use plans::refuse_pushes;
use serde_json::{Value, json};
use strata_confirm::Confirmer;
use strata_confirm::seams::{FakeClock, ScriptedAuth, Verdict};
use strata_daemon::handlers::{self, Server, Trackers};
use strata_daemon::startup::{Core, Daemon};
use strata_session::SessionSeam;
use strata_store::{Health, MoveState, PendingSource};
use strata_types::{CommitOid, SessionId};
use support::close::{Shell, call, new_only, ok, publish, publish_as_cli};
use support::*;

const FILE: &str = "src/index.ts";

/// When the next pass comes. Every row here is due by then.
const NEXT: Duration = Duration::from_secs(60);

/// How long a session is kept behind by the work of others.
const OTHERS_FIRST: Duration = Duration::from_secs(10 * 60);

/// The lock wait is one that no step here comes near: a request that is not
/// let through in time fails its test.
fn fixture() -> Dfx {
    let mut fx = Dfx::with(&["front", "tool"]);
    fx.lock_wait = Duration::from_secs(30);
    fx
}

fn until(what: &str, test: impl Fn() -> bool) {
    let start = Instant::now();
    while !test() {
        let late = start.elapsed() > Duration::from_secs(20);
        assert!(!late, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A commit on `repo`'s main, fetched. A session made before is behind it.
fn land(fx: &Dfx, core: &Core, repo: &str, file: &str) -> CommitOid {
    let main = fx.main(repo);
    let head = fx.sb.commit(&main, &[(file, b"upstream\n")], file);
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    core.gits[&repo_name(repo)].fetch("origin", "main").unwrap();
    CommitOid::try_from(head).unwrap()
}

fn head(core: &Core, id: &SessionId, repo: &str) -> CommitOid {
    let rec = core.store.session(id).unwrap().unwrap();
    rec.manifest.repos[&repo_name(repo)].head.clone()
}

fn pass(d: &Daemon<'_>) {
    pass_after(d, NEXT);
}

/// The catch-up pass that comes `later` than now.
fn pass_after(d: &Daemon<'_>, later: Duration) {
    handlers::catch_up_pass(d, SystemTime::now() + later);
}

fn sync(server: &Server<'_, '_>, id: &SessionId) -> Value {
    call(
        server,
        "sync",
        json!({ "session": id, "check": false, "cwd": null }),
    )
}

/// `publish` and `sync` refuse `id`'s `tool` for the commit that it is based on.
/// What to do about it begins with `says`.
#[track_caller]
fn refused(server: &Server<'_, '_>, core: &Core, id: &SessionId, own: &str, says: &str) {
    let refusals = [
        (
            publish(server, core, id, "tool", &[own]),
            "base_not_on_main",
        ),
        (sync(server, id), "base_diverged"),
    ];
    for (reply, reason) in refusals {
        let detail = &reply["error"]["detail"];
        assert_eq!(detail["reason"], reason, "{reply}");
        let fix = detail["fix"].as_str().unwrap_or_default();
        assert!(fix.starts_with(says), "{reply}");
    }
}

/// A request that is nobody's publish or sync, for the session `id`.
fn mark_active(server: &Server<'_, '_>, id: &SessionId) -> Value {
    let ask = json!({ "session": id, "state": "active", "note": null, "agent": null });
    call(server, "mark", ask)
}

/// What an agent's hook sends after every command.
fn after_command(server: &Server<'_, '_>, id: &SessionId) -> Value {
    let ask = json!({
        "session": id, "repo": "tool", "paths": [],
        "reason": { "kind": "ToolCall", "id": "call-1" },
    });
    call(server, "checkpoint", ask)
}

/// The move of `id`'s `tool` to `target` gave way: the workspace is where it
/// was, nothing is left of the move, and the row counts no attempt. The next
/// pass makes it.
#[track_caller]
fn gave_way(d: &Daemon<'_>, id: &SessionId, target: &CommitOid) {
    let (core, tool) = (d.core, repo_name("tool"));
    assert_ne!(&head(core, id, "tool"), target, "the move did not give way");
    let row = core.store.rebase_pending_of(id, &tool).unwrap().unwrap();
    assert_eq!((row.attempts, row.reason.as_str()), (0, "pending"));
    for i in core.store.move_intents(id).unwrap() {
        let open = matches!(i.state, MoveState::Preparing | MoveState::Swapping);
        assert!(!open, "{i:?}");
        let staging = i.state == MoveState::Refused && i.staging.exists();
        assert!(!staging, "{i:?}");
    }
    pass(d);
    assert_eq!(&head(core, id, "tool"), target, "the next pass moves it");
}

/// Lets a paused move go on however its test ends.
struct Release<'a, 's>(&'a Daemon<'s>);
impl Drop for Release<'_, '_> {
    fn drop(&mut self) {
        self.0.sessions.release();
    }
}

/// A catch-up pass whose move of `tool` stands at `phase` while `request`
/// comes in. With `queued` the request needs what the move holds, so the move
/// goes on once it waits; without, it has to end while the move stands still.
fn meets(
    d: &Daemon<'_>,
    phase: &str,
    request: impl FnOnce() -> Value + Send,
    queued: Option<&(dyn Fn() -> bool + Sync)>,
) -> Value {
    meets_after(d, NEXT, phase, request, queued)
}

/// [`meets`] in the pass that comes `later` than now.
fn meets_after(
    d: &Daemon<'_>,
    later: Duration,
    phase: &str,
    request: impl FnOnce() -> Value + Send,
    queued: Option<&(dyn Fn() -> bool + Sync)>,
) -> Value {
    let phase = format!("{phase}@tool");
    d.sessions.arm(SessionSeam::PauseAt { phase });
    std::thread::scope(|s| {
        let running = s.spawn(|| pass_after(d, later));
        let release = Release(d);
        d.sessions.wait_paused();
        let request = s.spawn(request);
        match queued {
            Some(queued) => until("the request waits", queued),
            None => until("the request ends", || request.is_finished()),
        }
        drop(release);
        running.join().unwrap();
        request.join().unwrap()
    })
}

/// A publish takes no lock of another repo's move, so it does not wait for
/// one. The move still gives way: it would only slow the publish down.
#[test]
fn a_publish_does_not_wait_for_a_background_move_of_another_repo() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (mine, other) = (new_only(&server, &["front"]), new_only(&server, &["tool"]));
    let target = land(&fx, &core, "tool", "up.txt");
    fx.sb.write(&ws(&core, &mine, "front"), FILE, b"mine\n");

    let request = || {
        let reply = publish(&server, &core, &mine, "front", &[FILE]);
        // The move still stood there when the publish was over.
        let holder = core.locks.in_flight(&other);
        json!({ "reply": reply, "holder": holder })
    };
    let done = meets(&d, "move.recheck", request, None);
    assert_eq!(done["holder"], "catch_up");
    let published = ok(done["reply"].clone());
    assert_eq!(published["published"][0]["push"]["kind"], "Pushed");
    gave_way(&d, &other, &target);
}

/// The same session, another repo: the publish needs the session's place,
/// which the move holds.
#[test]
fn a_publish_that_waits_for_the_session_makes_the_move_give_way() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["front", "tool"]);
    let target = land(&fx, &core, "tool", "up.txt");
    fx.sb.write(&ws(&core, &id, "front"), FILE, b"mine\n");

    let request = || publish(&server, &core, &id, "front", &[FILE]);
    let queued = || core.locks.queued(&id) > 0;
    ok(meets(&d, "move.recheck", request, Some(&queued)));
    gave_way(&d, &id, &target);
}

/// Another session, the same repo: the sync needs the repo's lock.
#[test]
fn a_sync_that_waits_for_the_repo_makes_the_move_give_way() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let ids = [new_only(&server, &["tool"]), new_only(&server, &["tool"])];
    let target = land(&fx, &core, "tool", "up.txt");

    // Whichever the pass did not begin with asks for its own sync.
    let moving = |id: &&SessionId| core.locks.in_flight(id).is_some();
    let request = || sync(&server, ids.iter().find(|id| !moving(id)).unwrap());
    let queued = || core.locks.repo_waiting(&repo_name("tool")) > 0;
    ok(meets(&d, "move.recheck", request, Some(&queued)));
    let behind: Vec<_> = ids
        .iter()
        .filter(|id| head(&core, id, "tool") != target)
        .collect();
    assert_eq!(behind.len(), 1, "one was synced, the other gave way");
    gave_way(&d, behind[0], &target);
}

/// Whatever needs the repo's lock has the move give way, not only a publish or a
/// sync, which ask for that as they come in.
#[test]
fn a_gc_that_waits_for_the_repo_makes_the_move_give_way() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let target = land(&fx, &core, "tool", "up.txt");

    let request = || call(&server, "gc", json!({ "repo": "tool" }));
    let queued = || core.locks.repo_waiting(&repo_name("tool")) > 0;
    ok(meets(&d, "move.recheck", request, Some(&queued)));
    gave_way(&d, &id, &target);
}

/// A move gives way until it swaps the workspace. From there it ends first:
/// a workspace is never left between two bases.
#[test]
fn a_move_gives_way_up_to_its_swap() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let queued = || core.locks.queued(&id) > 0;
    let request = || mark_active(&server, &id);
    for phase in ["move.prepare", "move.carry", "move.recheck"] {
        let target = land(&fx, &core, "tool", phase);
        ok(meets(&d, phase, request, Some(&queued)));
        gave_way(&d, &id, &target);
    }
    for phase in ["move.swap", "move.pin", "move.record", "move.old_tree"] {
        let target = land(&fx, &core, "tool", phase);
        ok(meets(&d, phase, request, Some(&queued)));
        assert_eq!(head(&core, &id, "tool"), target, "{phase}");
        let rec = core.store.session(&id).unwrap().unwrap();
        let row = &rec.workspaces[&repo_name("tool")];
        assert_eq!((row.health, &row.scene), (Health::Ok, &None), "{phase}");
    }
}

/// An agent that goes on while its session is moved sends a checkpoint after
/// every command. If those stopped the move, they would do it again and again.
#[test]
fn a_checkpoint_waits_for_the_move() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let target = land(&fx, &core, "tool", "up.txt");

    let queued = || core.locks.queued(&id) > 0;
    let request = || after_command(&server, &id);
    let taken = ok(meets(&d, "move.recheck", request, Some(&queued)));
    assert_eq!(head(&core, &id, "tool"), target);
    assert_eq!(taken["changed"], json!([]), "it is on the new base");
}

/// While a user's sync runs, no catch-up move starts, of whatever repo.
#[test]
fn no_move_starts_while_a_sync_runs() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (mine, other) = (new_only(&server, &["front"]), new_only(&server, &["tool"]));
    let target = land(&fx, &core, "tool", "up.txt");
    let wanted = land(&fx, &core, "front", "up.txt");

    let phase = "move.recheck@front".to_string();
    d.sessions.arm(SessionSeam::PauseAt { phase });
    std::thread::scope(|s| {
        let request = s.spawn(|| sync(&server, &mine));
        let release = Release(&d);
        d.sessions.wait_paused();
        pass(&d);
        assert_ne!(head(&core, &other, "tool"), target, "a move started");
        drop(release);
        ok(request.join().unwrap());
    });
    assert_eq!(head(&core, &mine, "front"), wanted);
    gave_way(&d, &other, &target);
}

/// Somebody always publishes somewhere, which puts a session off for ten minutes.
/// From then on its move gives way to what needs its own locks only.
#[test]
fn the_work_of_others_does_not_keep_a_session_behind_for_good() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (mine, other) = (new_only(&server, &["front"]), new_only(&server, &["tool"]));
    let target = land(&fx, &core, "tool", "up.txt");
    land(&fx, &core, "front", "up.txt");

    let phase = "move.recheck@front".to_string();
    d.sessions.arm(SessionSeam::PauseAt { phase });
    std::thread::scope(|s| {
        let request = s.spawn(|| sync(&server, &mine));
        let release = Release(&d);
        d.sessions.wait_paused();
        pass_after(&d, OTHERS_FIRST - NEXT);
        assert_ne!(head(&core, &other, "tool"), target, "too early");
        pass_after(&d, OTHERS_FIRST);
        assert_eq!(head(&core, &other, "tool"), target);
        drop(release);
        ok(request.join().unwrap());
    });

    let target = land(&fx, &core, "tool", "more.txt");
    let queued = || core.locks.queued(&other) > 0;
    let request = || mark_active(&server, &other);
    let done = meets_after(&d, OTHERS_FIRST, "move.recheck", request, Some(&queued));
    ok(done);
    gave_way(&d, &other, &target);
}

/// While a human decides, a publish holds no lock and stops no move. But what it
/// publishes is on the base that its checkout has now, and would be refused on any
/// other, after the human said yes. So that checkout stays, however long it has
/// been behind.
#[test]
fn a_checkout_is_not_moved_while_a_human_decides_about_it() {
    let mut fx = fixture();
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().publish.confirm = true;
    fx.write_config();
    let (auth, clock) = (
        ScriptedAuth::new(true, Ok(()), vec![Verdict::Hang]),
        FakeClock::new(),
    );
    let (prompts, takes) = (auth.log(), Duration::from_secs(600));
    let confirmer = Confirmer::with_seams(auth, clock.clone(), takes, Duration::from_millis(200));
    let core = fx.prepare_with(confirmer).unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let (id, other) = (new_only(&server, &["tool"]), new_only(&server, &["tool"]));
    let target = land(&fx, &core, "tool", "up.txt");
    fx.sb.write(&ws(&core, &id, "tool"), "own.txt", b"own\n");

    std::thread::scope(|s| {
        let request = s.spawn(|| publish(&server, &core, &id, "tool", &["own.txt"]));
        until("the prompt", || !prompts.shown().is_empty());
        for later in [NEXT, OTHERS_FIRST] {
            pass_after(&d, later);
            assert_ne!(head(&core, &id, "tool"), target, "after {later:?}");
        }
        assert_eq!(head(&core, &other, "tool"), target);
        clock.advance(takes);
        let refused = request.join().unwrap();
        assert_eq!(refused["error"]["code"], "NotConfirmed", "{refused}");
    });
    gave_way(&d, &id, &target);
}

/// A push replaced the commit that a checkout is based on. Until the checkout is
/// on the copy, `publish` and `sync` refuse it. So a publish or a sync of just
/// that one waits for its move and finds it where it should be. To a publish of
/// the session's other repo the move gives way.
#[test]
fn a_move_that_a_request_needs_is_finished_for_it() {
    for method in ["publish", "sync"] {
        a_replaced_checkout_is_moved_for(method);
    }
}

fn a_replaced_checkout_is_moved_for(method: &str) {
    let mut fx = fixture();
    let tool = repo_name("tool");
    fx.config.repos.get_mut(&tool).unwrap().publish.push = false;
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let author = new_only(&server, &["tool"]);
    fx.sb.write(&ws(&core, &author, "tool"), FILE, b"mine\n");
    ok(publish(&server, &core, &author, "tool", &[FILE]));
    let id = new_only(&server, &["front", "tool"]);
    let replaced = head(&core, &id, "tool");
    land(&fx, &core, "tool", "up.txt");

    // The push cannot move the checkout while somebody stands in it.
    let shell = Shell::standing_in(&ws(&core, &id, "tool"));
    let pushed = ok(call(&server, "push", json!({ "repo": "tool" })));
    drop(shell);
    assert_eq!(pushed["replayed"]["commits"], 1, "{pushed}");
    let copy: CommitOid = serde_json::from_value(pushed["commit"].clone()).unwrap();
    // Nobody has to do anything about that but wait.
    let own = "own.txt";
    fx.sb.write(&ws(&core, &id, "tool"), own, b"own\n");
    refused(&server, &core, &id, own, "wait: a push replaced");
    let row = || core.store.rebase_pending_of(&id, &tool).unwrap().unwrap();
    let before = row();
    assert_eq!(before.source, PendingSource::Replay);

    fx.sb.write(&ws(&core, &id, "front"), FILE, b"mine\n");
    let queued = || core.locks.queued(&id) > 0;
    let other = || publish(&server, &core, &id, "front", &[FILE]);
    ok(meets(&d, "move.recheck", other, Some(&queued)));
    assert_eq!(head(&core, &id, "tool"), replaced, "it did not give way");
    assert_eq!((row().rev, row().attempts), (before.rev, before.attempts));

    if method == "sync" {
        let queued = || core.locks.repo_waiting(&tool) > 0;
        let synced = meets(&d, "move.recheck", || sync(&server, &id), Some(&queued));
        assert_eq!(ok(synced)["repos"]["tool"]["result"], "up_to_date");
        assert_eq!(head(&core, &id, "tool"), copy);
        return;
    }
    // The cli takes a checkpoint first, and that already needs the session.
    let publish = || publish_as_cli(&server, &id, "tool", &[own]);
    let published = ok(meets(&d, "move.recheck", publish, Some(&queued)));
    let commit = published["published"][0]["commit"].as_str().unwrap();
    let parent = fx
        .sb
        .git(&fx.main("tool"), &["rev-parse", &format!("{commit}^")]);
    assert_eq!(parent, copy.as_str());
}

/// A push that replaced a commit, but could not send the copy. No pass moves the
/// checkout as long as origin lacks it, so nobody is told to wait for that.
#[test]
fn a_copy_that_origin_refused_is_left_to_a_person() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let kept = |reply: Value| {
        let detail = &reply["error"]["detail"];
        assert_eq!(detail["kind"], "PushRefused", "{reply}");
        detail.clone()
    };
    let author = new_only(&server, &["tool"]);
    fx.sb.write(&ws(&core, &author, "tool"), FILE, b"mine\n");
    refuse_pushes(&fx, "tool", true);
    kept(publish(&server, &core, &author, "tool", &[FILE]));
    let id = new_only(&server, &["tool"]);
    let replaced = head(&core, &id, "tool");
    refuse_pushes(&fx, "tool", false);
    land(&fx, &core, "tool", "up.txt");
    refuse_pushes(&fx, "tool", true);

    let push = || call(&server, "push", json!({ "repo": "tool" }));
    let detail = kept(push());
    assert_eq!(detail["replayed"]["commits"], 1, "{detail}");
    pass_after(&d, OTHERS_FIRST);
    assert_eq!(head(&core, &id, "tool"), replaced);
    let own = "own.txt";
    fx.sb.write(&ws(&core, &id, "tool"), own, b"own\n");
    let says = "ask the human to run git-strata push tool: ";
    refused(&server, &core, &id, own, says);

    refuse_pushes(&fx, "tool", false);
    let copy = ok(push())["commit"].clone();
    pass(&d);
    assert_eq!(json!(head(&core, &id, "tool")), copy);
    ok(publish(&server, &core, &id, "tool", &[own]));
}

/// The session changed what main has changed too, so no pass ever moves it to the
/// copy. A sync that a person approves does, and loses nothing of the replaced
/// commit. The call that settles the conflicts needs the approval as well.
#[test]
fn a_conflict_with_the_copy_is_left_to_a_person() {
    let mut fx = fixture();
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.publish.push = false;
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let author = new_only(&server, &["tool"]);
    fx.sb.write(&ws(&core, &author, "tool"), FILE, b"mine\n");
    ok(publish(&server, &core, &author, "tool", &[FILE]));
    let (id, both) = (new_only(&server, &["tool"]), "up.txt");
    let root = ws(&core, &id, "tool");
    fx.sb.write(&root, both, b"own\n");
    land(&fx, &core, "tool", both);
    let copy = ok(call(&server, "push", json!({ "repo": "tool" })))["commit"].clone();
    pass_after(&d, OTHERS_FIRST);
    assert_ne!(json!(head(&core, &id, "tool")), copy);

    let way = format!("cd ~ && git-strata sync --session {id} --repo tool --accept-diverged");
    refused(
        &server,
        &core,
        &id,
        both,
        &format!("ask the human to approve {way}: "),
    );
    let sync = |approved: bool, keep: &[&str], at: &Value| {
        let ask = json!({
            "session": id, "check": false, "cwd": null, "accept_diverged": approved,
            "keep": keep, "target": at["target"]["head"], "generation": at["generation"],
        });
        call(&server, "sync", ask)
    };
    let refusal = |reply: Value| reply["error"]["detail"].clone();
    let report = refusal(sync(true, &[], &Value::Null));
    assert_eq!(report["reason"], "sync_conflict", "{report}");
    let again = refusal(sync(false, &[both], &report));
    assert_eq!(again["reason"], "base_diverged", "{again}");
    let fix = again["fix"].as_str().unwrap();
    assert!(fix.contains("resolve them with --accept-diverged in that call too"));
    ok(sync(true, &[both], &report));
    assert_eq!(json!(head(&core, &id, "tool")), copy);
    let there = |file| std::fs::read_to_string(root.join(file)).unwrap();
    assert_eq!(
        (there(FILE).as_str(), there(both).as_str()),
        ("mine\n", "own\n")
    );
    ok(publish(&server, &core, &id, "tool", &[both]));
}

/// `publish_plan` never waits behind another writer. A move that gives way is
/// not one: the plan waits it out instead of refusing the publish.
#[test]
fn a_plan_that_needs_the_repo_waits_for_the_move_to_give_way() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let target = land(&fx, &core, "tool", "up.txt");
    // A file of its own, so that the plan's session can also be moved.
    fx.sb.write(&ws(&core, &id, "tool"), "mine.txt", b"mine\n");
    let cp = checkpoint(&core, &id, "tool");
    let ask = json!({ "group": group(vec![batch(&id, "tool", cp.id, &["mine.txt"])]) });

    let request = || {
        // Without the tracking ref the plan has to fetch, under the lock.
        let main = fx.main("tool");
        let tracking = "refs/strata/remotes/origin/main";
        fx.sb.git(&main, &["update-ref", "-d", tracking]);
        call(&server, "publish_plan", ask)
    };
    let queued = || core.locks.repo_waiting(&repo_name("tool")) > 0;
    ok(meets(&d, "move.recheck", request, Some(&queued)));
    gave_way(&d, &id, &target);
}

/// A drain waits for the pass, so a move gives way to it as well.
#[test]
fn a_move_gives_way_to_a_drain() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let target = land(&fx, &core, "tool", "up.txt");

    let drain = |on: bool| call(&server, "drain", json!({ "prepare": on }));
    ok(meets(&d, "move.recheck", || drain(true), None));
    ok(drain(false));
    gave_way(&d, &id, &target);
}
