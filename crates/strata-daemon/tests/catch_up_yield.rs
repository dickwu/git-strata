//! A user's publish or sync goes before the daemon's own catch-up moves: one
//! that runs gives way, none starts meanwhile, and what gave way is made later
//! as if it had not been tried.

mod support;

use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{self, Server, Trackers};
use strata_daemon::startup::{Core, Daemon};
use strata_session::SessionSeam;
use strata_store::{Health, MoveState};
use strata_types::{CommitOid, SessionId};
use support::close::{call, new_only, ok, publish};
use support::*;

const FILE: &str = "src/index.ts";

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

/// One catch-up pass, late enough for every row to be due.
fn pass(d: &Daemon<'_>) {
    handlers::catch_up_pass(d, SystemTime::now() + Duration::from_secs(3600));
}

fn sync(server: &Server<'_, '_>, id: &SessionId) -> Value {
    call(
        server,
        "sync",
        json!({ "session": id, "check": false, "cwd": null }),
    )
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
    let phase = format!("{phase}@tool");
    d.sessions.arm(SessionSeam::PauseAt { phase });
    std::thread::scope(|s| {
        let running = s.spawn(|| pass(d));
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
    let checkpoint = || {
        let ask = json!({
            "session": id, "repo": "tool", "paths": [],
            "reason": { "kind": "Manual", "message": "m" },
        });
        call(&server, "checkpoint", ask)
    };
    for phase in ["move.prepare", "move.carry", "move.recheck"] {
        let target = land(&fx, &core, "tool", phase);
        ok(meets(&d, phase, checkpoint, Some(&queued)));
        gave_way(&d, &id, &target);
    }
    for phase in ["move.swap", "move.pin", "move.record", "move.old_tree"] {
        let target = land(&fx, &core, "tool", phase);
        ok(meets(&d, phase, checkpoint, Some(&queued)));
        assert_eq!(head(&core, &id, "tool"), target, "{phase}");
        let rec = core.store.session(&id).unwrap().unwrap();
        let row = &rec.workspaces[&repo_name("tool")];
        assert_eq!((row.health, &row.scene), (Health::Ok, &None), "{phase}");
    }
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
