//! What gc retires keeps its size in the trash (daemon.md §5.12).

mod support;

use std::time::Duration;

use strata_daemon::startup::Daemon;
use support::*;

#[test]
fn what_gc_retires_keeps_its_figures() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    unused_base(&core.store, "tool", Duration::from_secs(60));

    d.du.report(false);
    assert!(d.du.wait_idle(Duration::from_secs(60)));
    let before = d.du.report(false)["store"]["trash"].clone();
    let report = core
        .store
        .gc_repo(&repo_name("tool"), Duration::ZERO)
        .unwrap();
    assert_eq!((report.base_gens, report.deps_sets), (1, 1), "{report:?}");
    let after = d.du.report(false)["store"]["trash"].clone();
    let grown = |k: &str| after[k].as_u64().unwrap() - before[k].as_u64().unwrap();
    assert_eq!(grown("entries"), 2, "{after}");
    assert_eq!(grown("logical"), 3_000 + 1_000, "{after}");
    assert_eq!(grown("unmeasured"), 0, "{after}");
    drop(d);
    core.close().unwrap();
}
