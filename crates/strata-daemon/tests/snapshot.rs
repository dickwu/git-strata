//! The snapshot RPCs through the daemon's handlers and socket (daemon.md,
//! "Snapshots"). What a capture proves is tested in strata-session; here it is
//! the replies, the lent Trackers, a panic, a restart and concurrent gcs. How a
//! snapshot ends is in `snapshot_end.rs`.

mod support;

use std::fs;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::snapshot::sweep;
use strata_daemon::startup::Daemon;
use strata_session::SessionSeam;
use strata_types::{CheckpointId, EntryKind, serde_rfc3339};
use support::snap::*;
use support::*;

#[test]
fn create_show_list_and_drop_tell_the_same_story() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        write(&core, &id, "tool", "changed\n");
        let ask = json!({ "session": id, "strict": true, "note": "before review" });
        let made = ok(call(server, "snapshot_create", ask));
        let snap = &made["snapshot"];
        assert_eq!(made["warnings"], json!([]));
        assert_eq!(
            (&snap["state"], &snap["complete"], &snap["strict"]),
            (&json!("ready"), &json!(true), &json!(true))
        );
        assert_eq!(
            (&snap["session"], &snap["note"]),
            (&json!(id), &json!("before review"))
        );
        assert_eq!(
            (&snap["reason"], &snap["released"], &snap["held_by"]),
            (&Value::Null, &Value::Null, &json!([]))
        );
        assert_eq!(snap["capture"]["attempts"], 1);
        let at = |key: &str| serde_rfc3339::parse(snap[key].as_str().unwrap()).unwrap();
        assert_eq!(
            at("expires").duration_since(at("created")).unwrap(),
            strata_daemon::SNAPSHOT_KEEP
        );

        let record = core.store.session(&id).unwrap().unwrap();
        assert_eq!(snap["repos"].as_object().unwrap().len(), 2);
        for (repo, ws) in &record.manifest.repos {
            let (got, pin) = (&snap["repos"][repo.as_str()], &snap["pins"][repo.as_str()]);
            assert_eq!(
                (&got["head"], &got["base"]),
                (&json!(ws.head), &json!(ws.base)),
                "{repo}"
            );
            assert_eq!(
                got["generation"], record.workspaces[repo].generation,
                "{repo}"
            );
            assert_eq!(got["tracked"], ws.tracked, "{repo}");
            assert_eq!(got["checkpoint"].is_u64(), ws.tracked, "{repo}: {got}");
            assert_eq!(
                (&got["uncaptured"], &got["deps"]["drift"]),
                (&json!([]), &json!([])),
                "{repo}: {got}"
            );
            assert_eq!(
                (&pin["state"], &pin["oid"]),
                (&json!("held"), &json!(ws.head)),
                "{repo}"
            );
            let kept = format!("{} {}", pin["ref"].as_str().unwrap(), ws.head);
            assert_eq!(snapshot_refs(&fx, repo.as_str()), [kept]);
        }

        let one = json!({ "snapshot": snap["id"] });
        assert_eq!(ok(call(server, "snapshot_show", one.clone())), made);
        let rows = list(server, json!({ "session": id }));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["repos"], json!(["front", "tool"]));
        for key in [
            "id", "session", "state", "strict", "complete", "note", "created", "expires", "reason",
            "released",
        ] {
            assert_eq!(rows[0][key], snap[key], "{key}");
        }

        let dropped = ok(call(server, "snapshot_drop", one.clone()));
        let expected = json!({
            "snapshot": snap["id"], "session": id, "state": "released", "reason": "dropped",
            "already": false, "pending": [], "moved": [], "base_rev_unreferenced": [],
        });
        assert_eq!(dropped, expected);
        assert_eq!(
            ok(call(server, "snapshot_drop", one.clone()))["already"],
            true
        );
        assert!(snapshot_refs(&fx, "tool").is_empty() && snapshot_refs(&fx, "front").is_empty());

        assert!(
            list(server, json!({})).is_empty(),
            "released ones only with `all`"
        );
        assert_eq!(list(server, json!({ "all": true }))[0]["state"], "released");
        let after = ok(call(server, "snapshot_show", one))["snapshot"].clone();
        assert_eq!(
            (&after["state"], &after["reason"], &after["pins"]),
            (&json!("released"), &json!("dropped"), &json!({}))
        );
        assert_eq!(
            (&after["repos"], &after["capture"]),
            (&snap["repos"], &snap["capture"]),
            "the record still says what it was"
        );
    });
}

/// The daemon lends its warm Trackers. A write right before the request is
/// captured whether or not its file event arrived, and the Trackers are back
/// in place for the next request.
#[test]
fn a_warm_capture_sees_the_last_write_and_gives_the_trackers_back() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, trackers, server| {
        let id = session(server);
        let tool = repo_name("tool");
        let record = core.store.session(&id).unwrap().unwrap();
        let (state, generation) = (
            &record.manifest.repos[&tool],
            record.workspaces[&tool].generation,
        );
        // True unless a warm Tracker knows that nothing changed.
        let unpublished = |flush| {
            let _catalog = core.admit();
            trackers.unpublished(&id, &tool, state, generation, flush)
        };
        assert!(unpublished(true), "no Tracker yet");
        ok(call(server, "snapshot_create", json!({ "session": id })));
        // Late events of the `new` may still mark the Tracker stale.
        let until = Instant::now() + Duration::from_secs(60);
        while unpublished(false) {
            assert!(Instant::now() < until, "no warm Tracker that found nothing");
            ok(call(server, "snapshot_create", json!({ "session": id })));
        }

        for round in 0..4 {
            let text = format!("round {round}\n");
            write(&core, &id, "tool", &text);
            let snap =
                ok(call(server, "snapshot_create", json!({ "session": id })))["snapshot"].clone();
            let cp = snap["repos"]["tool"]["checkpoint"].as_i64().unwrap();
            let cp = core.store.checkpoint(&id, CheckpointId::from(cp)).unwrap();
            assert_eq!(cp.entries.len(), 1, "{cp:?}");
            let EntryKind::Modified { blob } = &cp.entries[0].kind else {
                panic!("{cp:?}")
            };
            assert_eq!(
                core.store.read_blob(blob, 1 << 16).unwrap(),
                text.as_bytes()
            );
        }
    });
}

#[test]
fn a_dirty_sibling_is_named_or_refused() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        write(&core, &id, "front", "local\n");
        let made = ok(call(server, "snapshot_create", json!({ "session": id })));
        let snap = &made["snapshot"];
        assert_eq!(
            (&snap["state"], &snap["complete"]),
            (&json!("ready"), &json!(false))
        );
        let left_out =
            json!([{ "kind": "untracked_changes", "paths": ["src/index.ts"], "count": 1 }]);
        assert_eq!(snap["repos"]["front"]["uncaptured"], left_out);
        assert!(snap["repos"]["front"].get("checkpoint").is_none());
        let warning = json!({
            "kind": "uncaptured", "repo": "front", "what": "untracked_changes", "count": 1,
            "message": "front: the snapshot leaves out local changes of this untracked repo (1): src/index.ts",
        });
        assert_eq!(made["warnings"], json!([warning]));
        assert_eq!(
            ok(call(
                server,
                "snapshot_show",
                json!({ "snapshot": snap["id"] })
            )),
            made
        );
        assert_eq!(list(server, json!({}))[0]["complete"], false);

        let no = call(
            server,
            "snapshot_create",
            json!({ "session": id, "strict": true }),
        );
        assert_eq!(refused(&no), ("Dirty", "snapshot_incomplete"));
        assert_eq!(
            no["error"]["detail"]["uncaptured"],
            json!({ "front": left_out })
        );
        assert_eq!(
            list(server, json!({ "all": true })).len(),
            1,
            "a refusal leaves no record"
        );
    });
}

/// Drift is named, not refused: the manifest still holds everything the
/// workspace does.
#[test]
fn deps_that_drifted_are_named() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        fs::write(ws(&core, &id, "tool").join("package.json"), NEW_DEP).unwrap();
        let ask = json!({ "session": id, "strict": true });
        let made = ok(call(server, "snapshot_create", ask));
        let snap = &made["snapshot"];
        assert_eq!(
            (&snap["complete"], &snap["repos"]["tool"]["deps"]["drift"]),
            (&json!(true), &json!(["inputs"]))
        );
        let warning = json!({
            "kind": "deps_drift", "repo": "tool", "drift": ["inputs"],
            "message": "tool: its sealed dependency set does not match the install inputs",
        });
        assert_eq!(made["warnings"], json!([warning]));
    });
}

/// Nothing proves the content of a file that a process has mapped writable, so
/// a capture gives up on it and leaves nothing protected.
#[test]
fn a_file_that_never_holds_still_is_refused() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        write(&core, &id, "tool", "mapped\n");
        let path = ws(&core, &id, "tool").join("src/index.ts");
        let file = fs::OpenOptions::new().read(true).write(true).open(path);
        let file = file.unwrap();
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let (at, fd) = (std::ptr::null_mut(), file.as_raw_fd());
        // SAFETY: a fresh mapping of an open file, never read or written here;
        // it lasts until the test process ends.
        let map = unsafe { libc::mmap(at, 1, prot, libc::MAP_SHARED, fd, 0) };
        assert_ne!(map, libc::MAP_FAILED);

        let no = call(server, "snapshot_create", json!({ "session": id }));
        assert_eq!(refused(&no), ("Busy", "workspace_changing"));
        let detail = &no["error"]["detail"];
        assert_eq!(detail["attempts"], 3);
        assert!(detail["repos"]["tool"].is_object(), "{detail:#}");
        let rows = list(server, json!({ "all": true }));
        assert_eq!(
            (rows.len(), &rows[0]["state"], &rows[0]["reason"]),
            (1, &json!("released"), &json!("failed"))
        );
        assert!(snapshot_refs(&fx, "tool").is_empty());
    });
}

#[test]
fn a_bad_request_writes_nothing() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        for ttl in [0, 59, 90 * 24 * 3600 + 1] {
            let no = call(
                server,
                "snapshot_create",
                json!({ "session": id, "ttl_s": ttl }),
            );
            assert_eq!(refused(&no), ("InvalidInput", "ttl"), "{ttl}");
        }
        let no = call(
            server,
            "snapshot_create",
            json!({ "session": id, "note": "bad\u{1b}note" }),
        );
        assert_eq!(refused(&no), ("InvalidInput", "note"));
        let no = call(
            server,
            "snapshot_create",
            json!({ "session": "s-missingx" }),
        );
        assert_eq!(refused(&no).0, "NoSuchSession");
        for method in ["snapshot_show", "snapshot_drop"] {
            let no = call(server, method, json!({ "snapshot": "snap-missingx" }));
            assert_eq!(
                refused(&no),
                ("InvalidInput", "no_such_snapshot"),
                "{method}"
            );
        }
        assert!(list(server, json!({ "all": true })).is_empty());
    });
}

/// A ref that something else deleted no longer keeps the commit. A repo that
/// cannot be asked is a different thing, and the warning says which it is.
#[test]
fn show_warns_about_a_lost_ref_and_about_one_it_cannot_read() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        let snap =
            ok(call(server, "snapshot_create", json!({ "session": id })))["snapshot"].clone();
        let shown = || {
            let shown = ok(call(
                server,
                "snapshot_show",
                json!({ "snapshot": snap["id"] }),
            ));
            let warning = &shown["warnings"][0];
            json!([
                shown["snapshot"]["pins"]["tool"]["state"],
                warning["kind"],
                warning["repo"],
                shown["warnings"].as_array().unwrap().len(),
            ])
        };
        let main = fx.main("tool");
        let aside = main.with_extension("aside");
        std::fs::rename(&main, &aside).unwrap();
        assert_eq!(shown(), json!(["unknown", "ref_unknown", "tool", 1]));
        std::fs::rename(&aside, &main).unwrap();
        assert_eq!(shown(), json!(["held", null, null, 0]));
        let name = snap["pins"]["tool"]["ref"].as_str().unwrap();
        fx.sb.git(&main, &["update-ref", "-d", name]);
        assert_eq!(shown(), json!(["missing", "ref_lost", "tool", 1]));
    });
}

/// The daemon answers for a request that panicked half way and lives on. Its
/// capture never gets a manifest, and the next sweep clears it.
#[test]
fn a_panicked_capture_shows_no_manifest_and_is_swept() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, _, server| {
        let id = session(server);
        d.sessions.arm(SessionSeam::PanicAt {
            phase: "snapshot.verify".into(),
        });
        let no = call(server, "snapshot_create", json!({ "session": id }));
        assert_eq!(refused(&no), ("Unknown", "handler_panicked"));

        let rows = list(server, json!({}));
        assert_eq!(
            (&rows[0]["state"], &rows[0]["complete"], &rows[0]["repos"]),
            (&json!("capturing"), &Value::Null, &json!(["front", "tool"]))
        );
        let open = ok(call(
            server,
            "snapshot_show",
            json!({ "snapshot": rows[0]["id"] }),
        ))["snapshot"]
            .clone();
        assert_eq!(
            (&open["repos"], &open["capture"]),
            (&Value::Null, &Value::Null)
        );
        assert_eq!(open["pins"]["front"]["state"], "held");

        let done = sweep(d, SystemTime::now());
        assert_eq!(
            (
                &done["released"][0]["snapshot"],
                &done["released"][0]["reason"]
            ),
            (&rows[0]["id"], &json!("interrupted"))
        );
        assert!(snapshot_refs(&fx, "tool").is_empty() && snapshot_refs(&fx, "front").is_empty());
        ok(call(server, "snapshot_create", json!({ "session": id })));
    });
}

/// The daemon died during a capture. The next one serves, and gives that one
/// up without being asked; a verified snapshot goes on as it was.
#[test]
fn a_restarted_daemon_clears_the_open_capture_and_keeps_the_ready_one() {
    let mut fx = Dfx::new();
    fx.reconcile_every = Duration::from_millis(200);
    let core = fx.prepare().unwrap();
    let mut ready = Value::Null;
    with_server(&core, |d, _, server| {
        let id = session(server);
        ready = ok(call(server, "snapshot_create", json!({ "session": id })))["snapshot"].clone();
        d.sessions.arm(SessionSeam::StopAt {
            phase: "snapshot.capture@tool".into(),
        });
        call(server, "snapshot_create", json!({ "session": id }));
        assert_eq!(list(server, json!({})).len(), 2);
    });
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    serving(&d, || {
        let ask = |method: &str, params: Value| over_socket(&fx.socket(), method, params);
        let start = Instant::now();
        let rows = loop {
            let found = ask("snapshot_list", json!({ "all": true }));
            let last = ask("daemon_status", json!({}))["reconcile"]["last"].clone();
            let rows = found["snapshots"].as_array().unwrap().clone();
            // The sweep at startup skips a session whose queue is taken, so a
            // later pass may be the one that releases it.
            if rows[0]["state"] == "released" && last["snapshots"] == quiet() {
                break rows;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "{rows:?} {last}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!((rows.len(), &rows[0]["reason"]), (2, &json!("interrupted")));
        let shown = ask("snapshot_show", json!({ "snapshot": ready["id"] }));
        assert_eq!(shown["snapshot"], ready);
    });
    assert_eq!(snapshot_refs(&fx, "tool").len(), 1);
    drop(d);
    core.close().unwrap();
}

/// Gc requests of both kinds run all through six captures. None of them fails,
/// and every snapshot can be read afterwards. A gc request keeps young rows
/// anyway: what a pin alone saves is tested in strata-store and
/// strata-session, where a gc can be told to keep nothing.
#[test]
fn gc_requests_run_beside_captures() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        let finished = AtomicBool::new(false);
        std::thread::scope(|s| {
            let gc = s.spawn(|| {
                let mut rounds = 0;
                while !finished.load(Ordering::SeqCst) || rounds == 0 {
                    ok(call(server, "gc", json!({ "repo": null })));
                    ok(call(server, "gc", json!({ "repo": null, "store": true })));
                    rounds += 1;
                }
            });
            let captures = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for round in 0..6 {
                    write(&core, &id, "tool", &format!("round {round}\n"));
                    ok(call(
                        server,
                        "snapshot_create",
                        json!({ "session": id, "strict": true }),
                    ));
                }
            }));
            finished.store(true, Ordering::SeqCst);
            gc.join().unwrap();
            captures.unwrap_or_else(|p| std::panic::resume_unwind(p));
        });
        let rows = list(server, json!({}));
        assert_eq!(rows.len(), 6);
        for row in rows {
            let shown = ok(call(
                server,
                "snapshot_show",
                json!({ "snapshot": row["id"] }),
            ));
            assert_eq!(shown["warnings"], json!([]), "{shown:#}");
            let cp = shown["snapshot"]["repos"]["tool"]["checkpoint"]
                .as_i64()
                .unwrap();
            for entry in core
                .store
                .checkpoint(&id, CheckpointId::from(cp))
                .unwrap()
                .entries
            {
                let EntryKind::Modified { blob } = &entry.kind else {
                    panic!("{entry:?}")
                };
                core.store.read_blob(blob, 1 << 16).unwrap();
            }
        }
    });
}
