//! What the daemon says about the store's single writer and about gc
//! (daemon.md, "Store writer and pass log"): `daemon_status.store_writer`, a
//! stderr line for a write that takes long, and one for every gc pass.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{Server, Trackers};
use strata_daemon::rpc::parse_request;
use strata_daemon::startup::{self, Core, Daemon};
use strata_store::Seam;
use strata_types::serde_rfc3339;
use support::*;

/// Any write will do.
fn write(core: &Core) {
    core.store
        .record_fetch(&repo_name("tool"), true, None, SystemTime::now())
        .unwrap();
}

fn until<T>(what: &str, f: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "waited for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Lets a paused write go on when the test ends early, or its scope never does.
struct Release<'a>(&'a Core);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.store.release();
    }
}

/// Ends `serve`, on a failed assertion too.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn daemon_status_names_the_write_that_has_the_store() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let writer = || d.daemon_status(false).unwrap()["store_writer"].clone();
    let idle = json!({ "op": null, "since": null, "elapsed_ms": null, "waiting": 0 });
    assert_eq!(writer(), idle);

    core.store.arm(Seam::PauseBeforeCommit);
    thread::scope(|s| {
        s.spawn(|| write(&core));
        core.store.wait_paused();
        let _release = Release(&core);
        s.spawn(|| write(&core));
        // The reply does not wait for the store it reports on.
        let w = until("the second write to queue", || {
            Some(writer()).filter(|w| w["waiting"] == 1)
        });
        assert_eq!(w["op"], "record_fetch", "{w}");
        let since = serde_rfc3339::parse(w["since"].as_str().unwrap()).unwrap();
        assert!(since <= SystemTime::now(), "{w}");
        assert!(w["elapsed_ms"].is_u64(), "{w}");
    });
    assert_eq!(writer(), idle);
    drop(d);
    core.close().unwrap();
}

#[test]
fn a_write_that_takes_long_is_reported_on_stderr() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let listener = startup::bind(&core.opts.socket).unwrap();
    let stop = AtomicBool::new(false);
    let about_writer = || -> Vec<String> {
        let lines = fx.alerts().into_iter();
        lines.filter(|l| l.contains(" store writer: ")).collect()
    };
    thread::scope(|s| {
        s.spawn(|| strata_daemon::handlers::serve(&d, &listener, &stop).unwrap());
        let _stop = Stop(&stop);
        // It writes as well.
        fx.wait_first_gc("tool");
        core.store.arm(Seam::PauseBeforeCommit);
        s.spawn(|| write(&core));
        core.store.wait_paused();
        let release = Release(&core);
        s.spawn(|| write(&core));
        until("the line about the slow write", || {
            (!about_writer().is_empty()).then_some(())
        });
        drop(release);
        let lines = until("the line about its end", || {
            Some(about_writer()).filter(|l| l.len() == 2)
        });
        assert!(
            lines[0].contains("record_fetch has been writing for 5 s"),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("record_fetch ended after about "),
            "{lines:?}"
        );
    });
    drop(d);
    core.close().unwrap();
}

fn gc(server: &Server<'_, '_>, params: Value) -> Value {
    let line = json!({ "id": 1, "method": "gc", "params": params }).to_string();
    server.handle(parse_request(line.as_bytes()).unwrap()).0
}

#[test]
fn every_gc_pass_leaves_a_dated_line() {
    let mut fx = Dfx::new();
    fx.lock_wait = Duration::from_millis(100);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    // The lines `f` leaves, without the time in front.
    let lines = |f: &dyn Fn()| -> Vec<String> {
        fx.alerts.lock().unwrap().clear();
        f();
        let dated = |line: String| {
            let (at, rest) = line.split_once(' ').unwrap();
            serde_rfc3339::parse(at).unwrap_or_else(|e| panic!("{line}: {e}"));
            rest.to_owned()
        };
        fx.alerts().into_iter().map(dated).collect()
    };

    let hourly = lines(&|| {
        trackers.reconcile_once();
    });
    assert!(
        matches!(&hourly[..], [l] if l.starts_with("gc tool: nothing to do (")),
        "{hourly:?}"
    );

    let manual = lines(&|| assert_eq!(gc(&server, json!({ "repo": null }))["ok"], true));
    assert!(
        matches!(&manual[..], [a, b] if a.starts_with("gc tool: ") && b.starts_with("gc trash: ")),
        "{manual:?}"
    );
    let store = lines(&|| {
        assert_eq!(
            gc(&server, json!({ "repo": null, "store": true }))["ok"],
            true
        )
    });
    assert!(
        matches!(&store[..], [a, b] if a.starts_with("gc tool: ") && b.starts_with("gc --store: ")),
        "{store:?}"
    );

    // A pass that cannot run says why.
    let refused = lines(&|| {
        core.locks
            .with_repo(&repo_name("tool"), || {
                thread::scope(|s| s.spawn(|| trackers.reconcile_once()).join().unwrap());
                Ok(())
            })
            .unwrap();
    });
    assert!(
        matches!(&refused[..], [l] if l.starts_with("gc tool: Busy (lock_wait): ")),
        "{refused:?}"
    );
    drop(trackers);
    drop(d);
    core.close().unwrap();
}
