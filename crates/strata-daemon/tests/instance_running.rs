//! The lock probe a client uses instead of a connect, which could start the
//! daemon through launchd.
//!
//! The only test of its binary: a child that has not reached its exec shares
//! the lock its parent took, so a neighbour that runs git would make a take
//! fail now and then.

use std::sync::atomic::{AtomicBool, Ordering};

use strata_daemon::startup::{InstanceLock, instance_running};

#[test]
fn asking_whether_a_daemon_runs_neither_creates_nor_takes_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("daemon.lock");
    assert!(!instance_running(&path).unwrap());
    assert!(!path.exists());

    let held = InstanceLock::take(&path).unwrap();
    assert!(instance_running(&path).unwrap());
    drop(held);
    assert!(
        !instance_running(&path).unwrap(),
        "left by a stopped daemon"
    );

    // A daemon that starts while clients ask always gets the lock.
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    instance_running(&path).unwrap();
                }
            });
        }
        let refused = (0..500)
            .filter(|_| InstanceLock::take(&path).is_err())
            .count();
        stop.store(true, Ordering::SeqCst);
        assert_eq!(refused, 0);
    });
}
