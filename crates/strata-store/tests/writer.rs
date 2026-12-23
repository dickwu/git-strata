//! store.md §5.15: `Store::writer_status` says who writes now and how many
//! wait, and never waits itself.

mod support;

use std::time::{Duration, Instant, SystemTime};

use strata_store::*;
use strata_types::{MarkByKind, MarkState, SessionId};
use support::world::*;
use support::*;

fn mark(s: &Store) {
    s.set_mark(&sid(), MarkState::Done, None, MarkByKind::Cli, t(20))
        .unwrap();
}

fn wait_for_waiting(s: &Store, n: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while s.writer_status().waiting != n {
        assert!(Instant::now() < deadline, "{:?}", s.writer_status());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_hold_names_its_operation_and_counts_the_writes_behind_it() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let idle = s.writer_status();
    assert_eq!((&idle.hold, idle.waiting), (&None, 0));

    let before = SystemTime::now();
    s.arm(Seam::PauseBeforeCommit);
    std::thread::scope(|sc| {
        let first = sc.spawn(|| mark(&s));
        s.wait_paused();
        let st = s.writer_status();
        let hold = st.hold.expect("the paused write holds the writer");
        assert_eq!((hold.op.as_str(), st.waiting), ("set_mark", 0));
        assert!(hold.since >= before && hold.since <= SystemTime::now());

        let behind: Vec<_> = (0..2).map(|_| sc.spawn(|| mark(&s))).collect();
        wait_for_waiting(&s, 2);
        let later = s.writer_status().hold.expect("still the same write");
        assert_eq!((later.id, later.since), (hold.id, hold.since));
        assert!(later.held > hold.held);

        s.release();
        first.join().unwrap();
        behind.into_iter().for_each(|b| b.join().unwrap());
    });
    let idle = s.writer_status();
    assert_eq!((idle.hold, idle.waiting), (None, 0));
    s.close().unwrap();
}

/// A write that is refused and one that changes nothing give the writer up too.
#[test]
fn a_write_that_does_not_commit_leaves_no_hold() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let nobody = SessionId::try_from("s-nosuchxx".to_string()).unwrap();
    s.set_session_phase(&nobody, "refused").unwrap_err();
    assert!(!s.drop_pending(&sid(), &repo(), 1).unwrap());
    let st = s.writer_status();
    assert_eq!((st.hold, st.waiting), (None, 0));
    s.close().unwrap();
}
