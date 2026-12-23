//! Forks that do not get finished (session.md, "Forks"): a failure at any
//! step leaves nothing behind and the snapshot usable, and a crash leaves
//! what `new` would leave, for a human.

mod support;

use std::fs;

use strata_session::{SceneOp, SessionSeam, SessionState};
use strata_store::{ForkState, Lifecycle, ReleaseReason};
use strata_types::{Code, SessionId, SnapshotId};
use support::fork::{discard, files, fork};
use support::snap::{self, session, take, ws};
use support::*;

/// A parent with one edit, and a snapshot of it.
fn parent(fx: &Fx) -> (SessionId, SnapshotId) {
    let s = fx.sessions();
    let id = session(fx, &s, &["tool"]);
    fs::write(ws(fx, &id, "tool").join("src/index.ts"), "edited\n").unwrap();
    let snapshot = take(&s, &snap::ask(&id)).unwrap().request.id;
    (id, snapshot)
}

/// The fork of `parent` whose session has `lifecycle`.
fn left(fx: &Fx, parent: &SessionId, lifecycle: Lifecycle) -> SessionId {
    let store = fx.store();
    let mut found = store.forks_of(parent).unwrap().into_iter().filter(|f| {
        let row = store.session(&f.session).unwrap().unwrap();
        row.lifecycle == lifecycle
    });
    let one = found.next().expect("a fork in that state");
    assert!(found.next().is_none(), "only one of them");
    assert_eq!(one.state, ForkState::Creating);
    one.session
}

/// A fork that fails at `phases`, one after the other, and then one that does
/// not: the snapshot stays usable all along.
fn fails_at(phases: &[&str]) {
    let fx = Fx::new();
    let (id, snapshot) = parent(&fx);
    let s = fx.sessions();
    let clean = |phase: &str| {
        let kept = vec![format!(".repos/{id}"), id.to_string()];
        assert_eq!(fx.session_dirs(), kept, "{phase}");
        for repo in ["front", "tool"] {
            assert_eq!(fx.pins(repo).lines().count(), 1, "{phase}: {repo}");
        }
        assert_eq!(fx.store().snapshot_holds(&snapshot).unwrap(), [], "{phase}");
    };
    for phase in phases {
        s.arm(SessionSeam::FailAt {
            phase: (*phase).into(),
            errno: libc::ENOSPC,
        });
        let e = fork(&s, &snapshot).unwrap_err();
        clean(phase);
        if *phase == "new.enroll" {
            assert_eq!(fx.store().forks_of(&id).unwrap(), [], "nothing was written");
            continue;
        }
        let detail = e.detail.as_ref().unwrap();
        assert_eq!(detail["rolled_back"], true, "{phase}: {e:?}");
        assert_eq!(detail["op"], "fork", "{phase}");
        assert!(e.message.starts_with("fork s-"), "{phase}: {}", e.message);
    }
    let made = fork(&s, &snapshot).unwrap().manifest.id;
    let there = files(&ws(&fx, &made, "tool"));
    assert_eq!(there["src/index.ts"], "edited\n");
}

#[test]
fn a_fork_that_fails_while_it_is_cloned_leaves_nothing() {
    fails_at(&["new.enroll", "new.root", "new.workspace@tool"]);
}

#[test]
fn a_fork_that_fails_before_its_seeds_leaves_nothing() {
    fails_at(&["new.seed_caches@tool", "new.git@tool", "new.pin@tool"]);
}

#[test]
fn a_fork_that_fails_near_its_end_leaves_nothing() {
    fails_at(&["new.seed_files@tool", "new.fork_state@tool", "new.finalize"]);
}

/// Content that is gone from the store is a refusal, never an empty file.
#[test]
fn a_fork_whose_content_cannot_be_read_is_rolled_back() {
    let fx = Fx::new();
    let (id, snapshot) = parent(&fx);
    let s = fx.sessions();
    let record = fx.store().snapshot(&snapshot).unwrap().unwrap();
    let cp = snap::checkpoint_of(&fx, &record, "tool");
    let blob = match &cp.entries[0].kind {
        strata_types::EntryKind::Modified { blob } => blob.as_str(),
        other => panic!("{other:?}"),
    };
    let blobs = fx.root().join("store/blobs");
    fs::remove_file(blobs.join(&blob[..2]).join(blob)).unwrap();
    let e = fork(&s, &snapshot).unwrap_err();
    assert_eq!(e.detail.as_ref().unwrap()["rolled_back"], true, "{e:?}");
    assert_eq!(e.detail.as_ref().unwrap()["phase"], "workspace");
    left(&fx, &id, Lifecycle::Removed);
}

/// A crash is not undone: the session waits as `Unknown`, says it was being
/// forked, and no longer holds the snapshot.
fn cut_off_at(phase: &str) {
    let mut fx = Fx::new();
    let (id, snapshot) = parent(&fx);
    {
        let s = fx.sessions();
        s.arm(SessionSeam::StopAt {
            phase: phase.into(),
        });
        fork(&s, &snapshot).unwrap_err();
    }
    let cut = left(&fx, &id, Lifecycle::Creating);
    assert_eq!(fx.store().snapshot_holds(&snapshot).unwrap().len(), 1);

    fx.close_store();
    fx.reopen_store();
    let s = fx.sessions();
    assert_eq!(s.recover().unwrap().unknown, [cut.clone()]);
    let status = s.status(&cut).unwrap();
    assert_eq!(status.state, SessionState::Unknown);
    let scene = status.scene.unwrap();
    assert_eq!(scene.op, SceneOp::Fork);
    assert_eq!(scene.error.code, Code::Unknown);
    let message = &scene.error.message;
    assert!(message.starts_with("fork s-"), "{message}");
    assert_eq!(fx.store().snapshot_holds(&snapshot).unwrap(), []);

    discard(&s, &cut);
    left(&fx, &id, Lifecycle::Removed);
    let made = fork(&s, &snapshot).unwrap();
    assert_eq!(made.fork.state, ForkState::Ready);
    s.release_snapshot(&snapshot, ReleaseReason::Dropped)
        .unwrap();
}

#[test]
fn a_crash_while_a_fork_is_cloned_waits_for_a_human() {
    cut_off_at("new.workspace@tool");
}

#[test]
fn a_crash_before_the_start_is_recorded_waits_for_a_human() {
    cut_off_at("new.fork_state@tool");
}

#[test]
fn a_crash_before_a_fork_is_ready_waits_for_a_human() {
    cut_off_at("new.finalize");
}
