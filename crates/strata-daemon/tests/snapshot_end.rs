//! What ends a snapshot, what keeps it from ending, and who is told
//! (daemon.md, "Snapshots"), through the daemon's handlers and its sweep.

mod support;

use std::fs;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::Server;
use strata_daemon::snapshot::sweep;
use strata_daemon::startup::Daemon;
use strata_session::SessionSeam;
use strata_store::PublishPhase;
use strata_types::{Batch, CheckpointId, ReleaseGroup, SessionId};
use support::snap::*;
use support::*;

const SOON: Duration = Duration::from_secs(60);

/// A commit that no ref of the main checkout contains.
fn unpushed(fx: &Dfx, text: &str) -> String {
    let main = fx.main("tool");
    let oid = fx.sb.commit(&main, &[("only.txt", text.as_bytes())], text);
    fx.sb.git(&main, &["reset", "-q", "--hard", "HEAD~1"]);
    oid
}

/// `base_rev_unreferenced` of the release that let go of `oid`.
fn lost(oid: &str) -> Value {
    json!([{ "kind": "base_rev_unreferenced", "repo": "tool", "oid": oid }])
}

/// A snapshot of `id` whose ref something else moved to `other`.
fn moved(fx: &Dfx, server: &Server<'_, '_>, id: &SessionId, other: &str) -> Value {
    let snap = create(server, id);
    let name = snap["pins"]["tool"]["ref"].as_str().unwrap();
    fx.sb.git(&fx.main("tool"), &["update-ref", name, other]);
    snap
}

/// How many lines of the log say how to keep `oid`.
fn told(fx: &Dfx, oid: &str) -> usize {
    let how = format!("git branch NAME {oid}");
    fx.alerts().iter().filter(|l| l.contains(&how)).count()
}

/// A drop takes its turn in the queue of the session: it waits for a running
/// capture and then releases what that made.
#[test]
fn a_drop_during_a_capture_waits_for_it() {
    let mut fx = Dfx::new();
    fx.lock_wait = SOON;
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        d.sessions.arm(SessionSeam::PauseAt {
            phase: "snapshot.verify".into(),
        });
        let (made, dropped) = std::thread::scope(|s| {
            let _go_on = Unpause(d);
            let capture = s.spawn(|| call(server, "snapshot_create", json!({ "session": id })));
            assert!(d.sessions.wait_paused_timeout(SOON), "no capture");
            let open = one(&list(server, json!({}))[0]);
            let drop = s.spawn(|| call(server, "snapshot_drop", open));
            let start = Instant::now();
            while core.locks.queued(&id) == 0 {
                assert!(start.elapsed() < SOON, "the drop does not wait");
                std::thread::sleep(Duration::from_millis(5));
            }
            d.sessions.release();
            (ok(capture.join().unwrap()), ok(drop.join().unwrap()))
        });
        assert_eq!(made["snapshot"]["state"], "ready");
        assert_eq!(
            (&dropped["snapshot"], &dropped["state"], &dropped["reason"]),
            (
                &made["snapshot"]["id"],
                &json!("released"),
                &json!("dropped")
            )
        );
        assert!(snapshot_refs(&fx, "tool").is_empty());
    });
}

/// An unfinished publish of its checkpoint holds a snapshot. A drop is refused
/// at once; an expired one waits for a later sweep.
#[test]
fn an_unfinished_publish_holds_a_snapshot() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        write(&core, &id, "tool", "changed\n");
        let snap = create(server, &id);
        let cp = snap["repos"]["tool"]["checkpoint"].as_i64().unwrap();
        let batch = Batch {
            session: id,
            repo: repo_name("tool"),
            checkpoint: CheckpointId::from(cp),
            paths: rps(&["src/index.ts"]),
        };
        let group = ReleaseGroup {
            id: 0,
            batches: vec![batch],
        };
        let now = SystemTime::now();
        let publish = core.store.record_publish(&group, now).unwrap();
        let held = json!([{ "kind": "publish", "id": publish, "phase": "running" }]);

        let no = call(server, "snapshot_drop", one(&snap));
        assert_eq!(refused(&no), ("Busy", "snapshot_held"));
        assert_eq!(no["error"]["detail"]["held_by"], held);
        let shown = ok(call(server, "snapshot_show", one(&snap)));
        assert_eq!(shown["snapshot"]["held_by"], held);
        let waits = sweep(d, after_expiry());
        assert_eq!(
            (&waits["released"], &waits["failed"]),
            (&json!([]), &json!([]))
        );
        let why = &waits["skipped"][0]["error"]["detail"];
        assert_eq!(
            (&why["reason"], &why["held_by"]),
            (&json!("snapshot_held"), &held)
        );
        assert_eq!(snapshot_refs(&fx, "tool").len(), 1);

        let (from, to) = (PublishPhase::Running, PublishPhase::Done);
        let settled = core.store.set_publish_phase(publish, from, to, None, now);
        assert!(settled.unwrap());
        let done = sweep(d, after_expiry());
        assert_eq!(done["released"][0]["reason"], "expired", "{done:#}");
        assert!(snapshot_refs(&fx, "tool").is_empty());
    });
}

/// A ref that cannot be deleted keeps the snapshot, with everything it pins,
/// until a sweep can delete it. The log says so once, not every hour.
#[test]
fn a_ref_that_cannot_be_deleted_is_tried_again() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        let snap = create(server, &id);
        let name = snap["pins"]["tool"]["ref"].as_str().unwrap();
        // what a git that was killed while it wrote the ref leaves behind
        let stale = fx.main("tool").join(".git").join(format!("{name}.lock"));
        fs::write(&stale, "").unwrap();

        let dropped = ok(call(server, "snapshot_drop", one(&snap)));
        assert_eq!(
            (&dropped["state"], &dropped["pending"][0]["repo"]),
            (&json!("releasing"), &json!("tool")),
            "{dropped:#}"
        );
        for _ in 0..2 {
            let row = sweep(d, SystemTime::now())["failed"][0].clone();
            assert_eq!(
                (&row["snapshot"], &row["pending"][0]["repo"]),
                (&snap["id"], &json!("tool")),
                "{row:#}"
            );
        }
        let shown = ok(call(server, "snapshot_show", one(&snap)))["snapshot"].clone();
        assert_eq!(
            (&shown["state"], &shown["pins"]["tool"]["state"]),
            (&json!("releasing"), &json!("held"))
        );
        let id = snap["id"].as_str().unwrap();
        let said = fx.alerts().into_iter().filter(|line| line.contains(id));
        assert_eq!(said.count(), 1, "{:?}", fx.alerts());

        fs::remove_file(&stale).unwrap();
        let done = sweep(d, SystemTime::now());
        assert_eq!(done["released"][0]["reason"], "dropped", "{done:#}");
        assert!(snapshot_refs(&fx, "tool").is_empty());
    });
}

/// The caller of a drop is told in the reply, and after a sweep the reader of
/// the log.
#[test]
fn a_ref_that_something_else_moved_stays_and_is_named() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        let main = fx.main("tool");
        let other = fx.sb.commit(&main, &[("other.txt", b"other\n")], "other");
        let [dropped, expiring] = [(); 2].map(|()| moved(&fx, server, &id, &other));
        let at = json!([{ "repo": "tool", "oid": other }]);
        let reply = ok(call(server, "snapshot_drop", one(&dropped)));
        assert_eq!(
            (&reply["state"], &reply["moved"]),
            (&json!("released"), &at)
        );
        let swept = sweep(d, after_expiry());
        assert_eq!(swept["released"][0]["moved"], at, "{swept:#}");
        assert_eq!(snapshot_refs(&fx, "tool").len(), 2, "both stay");
        let said = |snap: &Value| {
            let id = snap["id"].as_str().unwrap();
            let lines = fx.alerts().into_iter();
            lines
                .filter(|l| l.contains(id) && l.contains(&other))
                .count()
        };
        assert_eq!((said(&dropped), said(&expiring)), (0, 1));
    });
}

/// `rm` ends a session, not its snapshots: they go on keeping the unpushed
/// commit it was based on. `rm` says that nothing else does, and until when.
/// Whoever takes the last ref away is told what git may prune now: the caller
/// of a drop in the reply, and after an expiry, which nobody waits for, the
/// reader of the daemon's log.
#[test]
fn the_last_ref_to_an_unpushed_commit_never_goes_unsaid() {
    let fx = Dfx::new();
    let (dropped, expiring) = (unpushed(&fx, "dropped"), unpushed(&fx, "expiring"));
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let snaps = [&dropped, &expiring].map(|oid| {
            let id = session_at(server, oid);
            let snap = create(server, &id);
            let rm = json!({ "session": id, "discard": false });
            let gone = ok(call(server, "rm", rm));
            assert!(gone.get("base_rev_unreferenced").is_none(), "{gone:#}");
            let kept_by = json!([
                { "snapshot": snap["id"], "state": "ready", "expires": snap["expires"] }
            ]);
            let expected = json!([{
                "kind": "base_rev_snapshot_only", "repo": "tool", "oid": oid,
                "snapshots": kept_by,
            }]);
            assert_eq!(gone["base_rev_snapshot_only"], expected);
            let shown = ok(call(server, "snapshot_show", one(&snap)));
            assert_eq!(shown["snapshot"], snap, "rm changes nothing about it");
            let no = call(server, "snapshot_create", json!({ "session": id }));
            assert_eq!(refused(&no).0, "NoSuchSession");
            snap
        });

        let reply = ok(call(server, "snapshot_drop", one(&snaps[0])));
        assert_eq!(reply["base_rev_unreferenced"], lost(&dropped));
        let swept = sweep(d, after_expiry());
        assert_eq!(swept["released"][0]["snapshot"], snaps[1]["id"]);
        assert_eq!(
            swept["released"][0]["base_rev_unreferenced"],
            lost(&expiring)
        );
        assert_eq!((told(&fx, &dropped), told(&fx, &expiring)), (0, 1));
    });
}

/// A release that stopped half way is finished by the next sweep, however long
/// the snapshot was to last. `rm` therefore names no expiry for it, and the
/// commit is told even when the ref was gone before that sweep.
#[test]
fn a_release_that_was_cut_off_names_no_expiry_and_still_tells() {
    let fx = Dfx::new();
    let oid = unpushed(&fx, "only");
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let stop = |phase: &str| {
            d.sessions.arm(SessionSeam::StopAt {
                phase: phase.into(),
            })
        };
        let id = session_at(server, &oid);
        let snap = create(server, &id);
        stop("snapshot.unref@tool");
        refused(&call(server, "snapshot_drop", one(&snap)));
        let rm = json!({ "session": id, "discard": false });
        let gone = ok(call(server, "rm", rm));
        assert_eq!(
            gone["base_rev_snapshot_only"][0]["snapshots"],
            json!([{ "snapshot": snap["id"], "state": "releasing", "expires": null }])
        );

        stop("snapshot.unpin");
        sweep(d, SystemTime::now());
        assert!(snapshot_refs(&fx, "tool").is_empty());
        assert_eq!(told(&fx, &oid), 0, "cut off after it deleted the ref");
        let done = sweep(d, SystemTime::now());
        assert_eq!(done["released"][0]["base_rev_unreferenced"], lost(&oid));
        assert_eq!(told(&fx, &oid), 1);
    });
}

#[test]
fn a_sweep_skips_a_busy_session_and_releases_what_expired() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        let ask = json!({ "session": id, "ttl_s": 60 });
        let snap = ok(call(server, "snapshot_create", ask))["snapshot"].clone();
        assert_eq!(sweep(d, SystemTime::now()), quiet());
        let later = SystemTime::now() + Duration::from_secs(61);
        let busy = core
            .locks
            .with_sessions(std::slice::from_ref(&id), || Ok(sweep(d, later)))
            .unwrap();
        assert_eq!(
            (&busy["released"], &busy["skipped"][0]["snapshot"]),
            (&json!([]), &snap["id"])
        );
        assert_eq!(snapshot_refs(&fx, "tool").len(), 1);

        let done = sweep(d, later);
        assert_eq!(
            (&done["skipped"], &done["failed"]),
            (&json!([]), &json!([]))
        );
        let row = &done["released"][0];
        assert_eq!(
            (&row["snapshot"], &row["state"], &row["reason"]),
            (&snap["id"], &json!("released"), &json!("expired"))
        );
        assert!(snapshot_refs(&fx, "tool").is_empty());
        assert_eq!(sweep(d, later), quiet());
    });
}

/// Between its expiry and the sweep a snapshot protects but must not be
/// taken for a usable one.
#[test]
fn an_expired_snapshot_reads_as_expired_until_it_is_swept() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = expired(&core, d, session(server));
        let shown = ok(call(server, "snapshot_show", json!({ "snapshot": id })));
        assert_eq!(
            (
                &shown["snapshot"]["state"],
                &shown["snapshot"]["pins"]["tool"]["state"]
            ),
            (&json!("expired"), &json!("held"))
        );
        assert_eq!(list(server, json!({}))[0]["state"], "expired");
    });
}

/// A drain waits for the daemon to be idle, so a sweep starts nothing once one
/// is asked for.
#[test]
fn a_sweep_gives_way_to_a_drain() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        expired(&core, d, session(server));
        let lease = ok(call(server, "drain", json!({ "on": true, "ttl_s": 120 })));
        assert_eq!(sweep(d, SystemTime::now()), quiet());
        assert_eq!(snapshot_refs(&fx, "tool").len(), 1);
        let off = json!({ "on": false, "lease_id": lease["lease_id"] });
        ok(call(server, "drain", off));
        let done = sweep(d, SystemTime::now());
        assert_eq!(done["released"][0]["reason"], "expired", "{done:#}");
    });
}

/// A bug that one snapshot meets is told, and does not keep the others from
/// ending.
#[test]
fn a_panic_over_one_snapshot_is_not_in_the_way_of_the_next() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        let [first, second] = [(); 2].map(|()| expired(&core, d, id.clone()));
        d.sessions.arm(SessionSeam::PanicAt {
            phase: "snapshot.unref@tool".into(),
        });
        let done = sweep(d, SystemTime::now());
        let (failed, released) = (&done["failed"], &done["released"]);
        assert_eq!(
            (&failed[0]["snapshot"], &failed[0]["error"]["detail"]),
            (&first, &json!({ "reason": "panicked" })),
            "{done:#}"
        );
        assert_eq!(released[0]["snapshot"], second, "{done:#}");
        let told = fx.alerts().into_iter().filter(|l| l.contains("panicked"));
        assert_eq!(told.count(), 1, "{:?}", fx.alerts());

        let done = sweep(d, SystemTime::now());
        assert_eq!(done["released"][0]["snapshot"], first, "{done:#}");
        assert!(snapshot_refs(&fx, "tool").is_empty());
    });
}

/// The first sweep does not wait an hour for the first reconcile pass. The
/// session is removed: a daemon that starts takes the queue of every live one
/// for a moment, and a sweep skips a queue that is taken.
#[test]
fn a_daemon_sweeps_when_it_starts() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let mut snapshot = Value::Null;
    with_server(&core, |d, _, server| {
        let id = session(server);
        snapshot = expired(&core, d, id.clone());
        ok(call(
            server,
            "rm",
            json!({ "session": id, "discard": false }),
        ));
    });
    let d = Daemon::start(&core).unwrap();
    serving(&d, || {
        let ask = |method: &str, params: Value| over_socket(&fx.socket(), method, params);
        let start = Instant::now();
        loop {
            let shown = ask("snapshot_show", json!({ "snapshot": snapshot }));
            if shown["snapshot"]["state"] == "released" {
                assert_eq!(shown["snapshot"]["reason"], "expired");
                break;
            }
            assert!(start.elapsed() < SOON, "{shown:#}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(ask("daemon_status", json!({}))["reconcile"]["runs"], 0);
    });
}

/// `eprintln!` panics when the log cannot be written, on a full disk for
/// example. The sweep goes on with the next snapshot, and its result still has
/// what the log did not take.
#[test]
fn a_sweep_does_not_depend_on_the_log() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        let main = fx.main("tool");
        let other = fx.sb.commit(&main, &[("other.txt", b"other\n")], "other");
        for _ in 0..2 {
            moved(&fx, server, &id, &other);
        }
        let log = fx.alerts.clone();
        let broken = std::thread::spawn(move || {
            let _held = log.lock().unwrap();
            panic!("from now on every line of the log panics")
        });
        assert!(broken.join().is_err());

        let swept = sweep(d, after_expiry());
        let released = swept["released"].as_array().unwrap();
        let at = json!([{ "repo": "tool", "oid": other }]);
        assert_eq!(released.len(), 2, "{swept:#}");
        assert!(released.iter().all(|r| r["moved"] == at), "{swept:#}");
        let log = fx.alerts.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!log.iter().any(|l| l.contains("snap-")), "{log:?}");
    });
}
