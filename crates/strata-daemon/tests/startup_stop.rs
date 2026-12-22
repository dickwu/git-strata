//! daemon.md §5.1a: a stop that arrives while a store attempt runs. The stop
//! flag and the signal handler belong to the process, so this test has a
//! binary of its own.

mod support;

use std::fs;
use std::time::{Duration, SystemTime};

use serde_json::Value;
use strata_daemon::{startup, worker};
use support::*;

#[test]
fn sigterm_during_a_store_attempt_ends_startup_before_its_long_work() {
    let fx = Dfx::new();
    fx.seed_pins();
    // The first thing `Daemon::start` does is to remove stale ref locks.
    let dir = fx.main("tool").join(".git/refs/strata/publish");
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join("main.lock");
    fs::write(&stale, "0000\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();

    let opts = fx.options();
    let fixture = opts.fixture.clone().unwrap();
    worker::serve(
        opts,
        || fx.confirmer(vec![]).0,
        move |repo| {
            // The store is open by now and the attempt goes on to succeed.
            // SAFETY: `serve` has installed a handler that only sets a flag.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            fixture.open_git(repo)
        },
    )
    .unwrap();

    assert!(stale.exists(), "startup went on after the stop");
    // Recorded and closed like a SIGTERM while serving.
    let record = fs::read(fx.config_dir.join("last_shutdown.json")).unwrap();
    let record: Value = serde_json::from_slice(&record).unwrap();
    assert_eq!(record["mode"], "sigterm", "{record}");
    assert_eq!(record.get("close_error"), Some(&Value::Null), "{record}");
    assert!(fx.config.paths.store().join("clean-shutdown").exists());
    assert!(!fx.socket().exists());
    startup::take_instance(&fx.options()).expect("daemon.lock must be available again");
}
