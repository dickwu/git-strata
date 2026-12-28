//! gui.md §5.5 (D11): guarded gc against a fake daemon on a temporary
//! socket (never the live one). The request sent and the status asked for
//! right before it, no deadline, one gc at a time while reads go on, and the
//! broken-connection error. Nothing is collected.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use strata_desktop_lib::daemon::{Daemon, Read, gc_params};

/// What the fake does with a gc after reading it. A dry run is always
/// answered at once.
#[derive(Clone, Copy)]
enum Mode {
    Answer,
    /// A publish began after the successful status check.
    Publishing,
    /// An older daemon took over the socket between the two requests.
    Replaced,
    /// Answer once the test sends on `release`.
    Hold,
    /// Close the connection without answering.
    Close,
}

/// What the fake does with a `daemon_status`.
#[derive(Clone)]
enum Status {
    Says(Value),
    /// As a daemon that still starts.
    Refuses,
    /// Keep the connection open and never answer.
    Silent,
}

struct Fake {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Value>>>,
    release: mpsc::Sender<()>,
}

fn collected() -> Value {
    json!({
        "done": [{ "repo": "web", "report": { "base_gens": 1, "deps_sets": 0, "stuck": [] } }],
        "skipped": [],
        "trash": { "removed": 0, "staged": 3, "young": 1, "refused": [], "stuck": [] },
        "orphans": [], "orphan_warnings": [],
    })
}

impl Fake {
    /// A daemon with nothing in the way of a gc.
    fn start(mode: Mode) -> Fake {
        let warnings = json!(["StorePoisoned", { "LongHold": { "repo": "web" } }]);
        let inflight = json!([{ "method": "sync", "phase": "running" }]);
        let status = json!({
            "features": ["gc.purge", "gc.guarded"], "warnings": warnings, "inflight": inflight, "catch_up": {}
        });
        Fake::with_status(mode, Status::Says(status))
    }

    fn with_status(mode: Mode, status: Status) -> Fake {
        let dir = tempfile::Builder::new()
            .prefix("gsgc")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = dir.path().join("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut silent = Vec::new();
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut line = String::new();
                if BufReader::new(&conn).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(req.clone());
                if req["method"] == "daemon_status" {
                    let mut r = json!({ "id": req["id"] });
                    match &status {
                        Status::Says(data) => (r["ok"], r["data"]) = (json!(true), data.clone()),
                        Status::Refuses => {
                            r["ok"] = json!(false);
                            r["error"] = json!({ "code": "Busy",
                                "message": "the daemon is starting",
                                "detail": { "reason": "starting" } });
                        }
                        Status::Silent => {
                            silent.push(conn);
                            continue;
                        }
                    }
                    let _ = conn.write_all(format!("{r}\n").as_bytes());
                    continue;
                }
                let mut answer = move |result: Result<Value, Value>| {
                    let r = match result {
                        Ok(data) => json!({ "id": req["id"], "ok": true, "data": data }),
                        Err(error) => json!({ "id": req["id"], "ok": false, "error": error }),
                    };
                    let _ = conn.write_all(format!("{r}\n").as_bytes());
                };
                let dry = line.contains("\"dry_run\":true");
                match mode {
                    _ if dry => answer(Ok(json!({ "dry_run": true, "preview": {} }))),
                    Mode::Close => {}
                    Mode::Answer => answer(Ok(collected())),
                    Mode::Publishing => answer(Err(json!({
                        "code": "Busy", "message": "a publish is running", "detail": { "reason": "publishing" }
                    }))),
                    Mode::Replaced => answer(Err(json!({
                        "rpc": "Failed", "message": "gc: unknown field `guarded`"
                    }))),
                    Mode::Hold => {
                        let wait = wait.clone();
                        std::thread::spawn(move || {
                            let _ = wait.lock().unwrap().recv();
                            answer(Ok(collected()));
                        });
                    }
                }
            }
        });
        Fake {
            _dir: dir,
            socket,
            seen,
            release,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }

    /// How many requests for `method` have come in.
    fn count(&self, method: &str) -> usize {
        let of_method = |r: &&Value| r["method"] == method;
        self.requests().iter().filter(of_method).count()
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Global scope and the normal age floor, with the daemon guard required.
#[test]
fn gc_sends_the_guarded_global_gc() {
    let fake = Fake::start(Mode::Answer);
    let d = Daemon::new(fake.socket.clone());
    let got = rt().block_on(d.gc()).unwrap();
    assert_eq!(got, collected(), "the reply comes back unchanged");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0]["method"], "daemon_status");
    assert_eq!(reqs[0]["params"], Read::DaemonStatus.params());
    assert_eq!(reqs[1]["method"], "gc");
    assert_eq!(
        reqs[1]["params"],
        json!({ "repo": null, "store": false, "guarded": true })
    );
    assert_eq!(gc_params(), reqs[1]["params"]);
}

/// A guard refusal after a clean preflight is final. No plain gc follows.
#[test]
fn gc_racing_with_publish_or_restart_returns_the_refusal_without_retrying() {
    for (mode, code, reason) in [
        (Mode::Publishing, "Busy", "publishing"),
        (Mode::Replaced, "InvalidInput", "rpc_failed"),
    ] {
        let fake = Fake::start(mode);
        let d = Daemon::new(fake.socket.clone());
        let e = rt().block_on(d.gc()).unwrap_err();
        assert_eq!((e.code.as_str(), e.reason()), (code, Some(reason)));
        assert!(e.detail.get("not_sent").is_none());
        assert_eq!(fake.count("gc"), 1);
        assert_eq!(fake.requests()[1]["params"]["guarded"], true);
    }
}

/// Check the daemon's list at the click, whatever the window knew from its last poll.
#[test]
fn gc_is_not_sent_after_an_unknown_outcome() {
    let publish = json!({ "UnknownPublish": { "id": 12 } });
    let push = json!({ "UnknownPush": { "repo": "web", "commit": "c", "scene": "/d/s" } });
    for (warnings, publishes, pushes) in [
        (json!([publish]), json!([12]), json!([])),
        (json!([push]), json!([]), json!(["web"])),
        (
            json!(["StorePoisoned", push, publish]),
            json!([12]),
            json!(["web"]),
        ),
    ] {
        // Also while another one still runs.
        let inflight = json!([{ "method": "push" }]);
        let status = Status::Says(json!({ "warnings": warnings, "inflight": inflight }));
        let fake = Fake::with_status(Mode::Answer, status);
        let d = Daemon::new(fake.socket.clone());
        let e = rt().block_on(d.gc()).unwrap_err();
        assert_eq!(e.code, "Busy", "{e:?}");
        assert_eq!(e.reason(), Some("unknown_outcome"));
        assert_eq!(e.detail["publishes"], publishes);
        assert_eq!(e.detail["pushes"], pushes);
        assert_eq!(e.detail["not_sent"], true);
        assert_eq!(fake.count("gc"), 0, "nothing was sent");
    }
}

/// A gc that is sent while one of these runs waits in the daemon for its
/// repo, and would go on right after a push that broke off.
#[test]
fn gc_is_not_sent_while_a_publish_or_push_runs() {
    for method in ["publish", "publish_execute", "push", "chain_resolve"] {
        let inflight = json!([{ "method": "sync" }, { "method": method, "phase": "running" }]);
        let status = Status::Says(json!({ "warnings": [], "inflight": inflight }));
        let fake = Fake::with_status(Mode::Answer, status);
        let d = Daemon::new(fake.socket.clone());
        let e = rt().block_on(d.gc()).unwrap_err();
        assert_eq!((e.code.as_str(), e.reason()), ("Busy", Some("publishing")));
        assert_eq!(e.detail["not_sent"], true);
        assert_eq!(fake.count("gc"), 0, "nothing was sent during {method}");
    }
}

/// The last poll can predate another client's gc, or a restart into a
/// daemon that deletes synchronously. Neither may receive the write.
#[test]
fn gc_rechecks_other_collectors_and_background_deletion_at_the_click() {
    let busy = json!({
        "features": ["gc.purge"], "warnings": [], "inflight": [{ "method": "gc" }]
    });
    let old = json!({ "features": [], "warnings": [], "inflight": [] });
    let purge_only = json!({ "features": ["gc.purge"], "warnings": [], "inflight": [] });
    let guard_only = json!({ "features": ["gc.guarded"], "warnings": [], "inflight": [] });
    for (status, code, reason) in [
        (busy, "Busy", "gc_running"),
        (old, "Unsupported", "daemon_too_old"),
        (purge_only, "Unsupported", "daemon_too_old"),
        (guard_only, "Unsupported", "daemon_too_old"),
    ] {
        let fake = Fake::with_status(Mode::Answer, Status::Says(status));
        let d = Daemon::new(fake.socket.clone());
        let e = rt().block_on(d.gc()).unwrap_err();
        assert_eq!((e.code.as_str(), e.reason()), (code, Some(reason)));
        assert_eq!(e.detail["not_sent"], true);
        assert_eq!(fake.count("gc"), 0);
    }
}

/// A status that says nothing about outcomes is no permission: without the
/// list of warnings or of requests, from a daemon that could not read its
/// store, from one that refuses the status, and from one that does not
/// answer in time. The next click asks again.
#[test]
fn gc_is_not_sent_without_a_status() {
    let unread = json!({ "warnings": [], "inflight": [], "catch_up": null });
    for (status, reason) in [
        (Status::Says(json!({ "inflight": [] })), "unsure"),
        (
            Status::Says(json!({ "warnings": null, "inflight": [] })),
            "unsure",
        ),
        (Status::Says(json!({ "warnings": [] })), "unsure"),
        (Status::Says(unread), "unsure"),
        (Status::Refuses, "starting"),
        (Status::Silent, "client_timeout"),
    ] {
        let fake = Fake::with_status(Mode::Answer, status);
        let d = Daemon::new(fake.socket.clone()).with_deadline(Duration::from_millis(300));
        let rt = rt();
        for n in 1..=2 {
            let e = rt.block_on(d.gc()).unwrap_err();
            assert_eq!((e.code.as_str(), e.reason()), ("Busy", Some(reason)));
            assert_eq!(e.detail["not_sent"], true, "{e:?}");
            assert_eq!((fake.count("daemon_status"), fake.count("gc")), (n, 0));
        }
    }
}

/// A gc waits for the locks of busy repos, so it has no deadline. A second
/// one is refused before any I/O while the first is unanswered; the preview
/// and the other reads still go out.
#[test]
fn gc_has_no_deadline_and_one_flight() {
    let fake = Fake::start(Mode::Hold);
    let d = Arc::new(Daemon::new(fake.socket.clone()).with_deadline(Duration::from_millis(300)));
    let rt = rt();
    let first = {
        let d = d.clone();
        rt.spawn(async move { d.gc().await })
    };
    for _ in 0..400 {
        if fake.count("gc") > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fake.requests().len(), 2, "the status and the gc");
    let e = rt.block_on(d.gc()).unwrap_err();
    assert_eq!(e.code, "Busy");
    assert_eq!(e.reason(), Some("request_in_flight"));
    let preview = rt.block_on(d.read(Read::GcPreview)).unwrap();
    assert_eq!(preview["dry_run"], true);
    // Well past the read deadline, the gc is still waiting.
    std::thread::sleep(Duration::from_millis(600));
    assert!(!first.is_finished());
    assert_eq!(fake.requests().len(), 3, "the refused gc sent nothing");
    fake.release.send(()).unwrap();
    assert_eq!(rt.block_on(first).unwrap().unwrap(), collected());
    // The slot is free again.
    fake.release.send(()).unwrap();
    rt.block_on(d.gc()).unwrap();
}

/// The connection broke after the request was written: the daemon may have
/// collected, so the error is `Unknown`, never a plain failure.
#[test]
fn gc_broken_connection_is_unknown() {
    let fake = Fake::start(Mode::Close);
    let d = Daemon::new(fake.socket.clone());
    let e = rt().block_on(d.gc()).unwrap_err();
    assert_eq!(e.code, "Unknown", "{e:?}");
    assert_eq!(e.reason(), Some("socket_closed"));
    assert!(e.detail.get("not_sent").is_none(), "{e:?}");
    assert_eq!(fake.count("gc"), 1);
}
