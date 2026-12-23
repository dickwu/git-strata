//! The first gc of each repo runs once the daemon serves (daemon.md §5.9): a
//! start does not wait for it, and it does not wait for the reconcile interval.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use strata_daemon::startup::{self, Daemon};
use support::*;

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let begun = Instant::now();
    while !ready() {
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "waited for {what}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_first_gc_runs_while_the_daemon_serves() {
    let mut fx = Dfx::with(&["app", "tool"]);
    fx.lock_wait = Duration::from_millis(100);
    fx.catch_up_every = Duration::from_millis(250);
    let core = fx.prepare().unwrap();
    let [app, tool] = ["app", "tool"].map(|repo| {
        let store = &core.store;
        store.base_dir(&unused_base(store, repo, 2 * strata_daemon::GC_KEEP))
    });
    let d = Daemon::start(&core).unwrap();
    assert!(app.exists() && tool.exists(), "the start did a gc");

    let listener = startup::bind(&core.opts.socket).unwrap();
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        // Ends `serve` on a failed assertion too, or the scope would never end.
        let _stop = StopOnDrop(&stop);
        core.locks
            .with_repo(&repo_name("app"), || {
                s.spawn(|| strata_daemon::handlers::serve(&d, &listener, &stop).unwrap());
                wait_until("the repo that is free", || !tool.exists());
                wait_until("a line about the other one", || {
                    let lines = fx.alerts();
                    lines
                        .iter()
                        .any(|l| l.contains(" gc app: Busy (lock_wait)"))
                });
                assert!(app.exists());
                Ok(())
            })
            .unwrap();
        wait_until("the repo that was held", || !app.exists());
        let reconcile = &d.daemon_status(false).unwrap()["reconcile"];
        assert_eq!(reconcile["runs"], 0, "{reconcile}");
    });
    let done = |repo: &str| {
        let lines = fx.alerts();
        let said = format!(" gc {repo}: base_gens=1 ");
        lines.iter().filter(|l| l.contains(&said)).count()
    };
    assert_eq!((done("app"), done("tool")), (1, 1), "{:?}", fx.alerts());
    drop(d);
    core.close().unwrap();
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
