//! `PendingChange::Idle`: the pending move of a session that nobody uses, what
//! a later main makes of it, and how long it is due once it is tried again.

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use strata_store::*;
use strata_types::{
    BaseGen, BaseManifest, CommitOid, DepsSet, DepsSetId, RepoName, SessionId, SessionManifest,
    TreeOid, WorkspaceState,
};
use support::*;

fn app() -> RepoName {
    RepoName::try_from("app".to_owned()).unwrap()
}
fn hex(c: char) -> String {
    c.to_string().repeat(40)
}
fn head(c: char) -> CommitOid {
    CommitOid::try_from(hex(c)).unwrap()
}
fn tree(c: char) -> TreeOid {
    TreeOid::try_from(hex(c)).unwrap()
}
fn deps(c: char) -> DepsSetId {
    DepsSetId::try_from(c.to_string().repeat(64)).unwrap()
}
fn t(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}
fn base(c: char) -> BaseGen {
    BaseGen {
        repo: app(),
        tree: tree(c),
        deps: deps('a'),
    }
}

/// An active session on base `1`, and its move to main at `2`, due since 20.
fn behind() -> (Env, Store, SessionId) {
    let env = env();
    let store = env.open();
    let set = DepsSet {
        id: deps('a'),
        repo: app(),
        inputs_hash: "0".repeat(64),
        platform: "darwin-arm64".into(),
        toolchain: "none".into(),
        dirs: Vec::new(),
    };
    store
        .record_deps_set(&set, DepsOrigin::Empty, None, t(1))
        .unwrap();
    let manifest = BaseManifest {
        tree: tree('1'),
        entries: BTreeMap::new(),
    };
    store.record_base_gen(&base('1'), &manifest, t(1)).unwrap();
    let id = SessionId::try_from("s-aaaaaaaa".to_owned()).unwrap();
    let root = env.root.join("sessions").join(id.as_str());
    let ws = WorkspaceState {
        base: base('1'),
        head: head('1'),
        path: root.join("app"),
        tracked: true,
    };
    let session = SessionManifest {
        id: id.clone(),
        ticket: None,
        agent: None,
        root,
        repos: BTreeMap::from([(app(), ws)]),
    };
    store.create_session(&session, t(10)).unwrap();
    let (from, to) = (Lifecycle::Creating, Lifecycle::Active);
    assert!(store.set_lifecycle(&id, from, to, None, t(11)).unwrap());
    let (from, to) = (base('1'), head('2'));
    let enrolled = store.enroll_main(&id, &app(), &from, &to, &tree('2'), None, t(20));
    assert!(enrolled.unwrap());
    (env, store, id)
}

fn row(store: &Store, id: &SessionId) -> RebasePending {
    store.rebase_pending_of(id, &app()).unwrap().unwrap()
}

fn change(store: &Store, id: &SessionId, change: PendingChange, at: u64) -> bool {
    let changes = [(id.clone(), change)];
    store.change_pending(&app(), &changes, t(at)).unwrap() == 1
}

fn defer(store: &Store, id: &SessionId, at: u64) {
    let (rev, why) = (row(store, id).rev, json!({ "path": "f", "publish": 7 }));
    let done = store.defer_pending(id, &app(), rev, "recent_writes", &why, t(at));
    assert!(done.unwrap());
}

#[test]
fn a_move_that_waits_for_its_session_forgets_its_attempts() {
    let (_env, store, id) = behind();
    for at in [30, 40, 50] {
        defer(&store, &id, at);
    }
    let before = row(&store, &id);
    assert_eq!((before.attempts, before.first_at), (3, t(20)));

    let idle = |rev: u64, attempts: u64| PendingChange::Idle { rev, attempts };
    let rev = before.rev;
    assert!(!change(&store, &id, idle(rev + 1, 3), 60), "another target");
    assert!(!change(&store, &id, idle(rev, 2), 60), "tried meanwhile");
    assert_eq!(row(&store, &id), before);
    assert!(change(&store, &id, idle(rev, 3), 60));
    // Behind since 20, whatever was tried.
    let expected = RebasePending {
        reason: SESSION_IDLE.into(),
        detail: Some(json!({ "publish": 7 })),
        attempts: 0,
        last_at: t(60),
        ..before
    };
    assert_eq!(row(&store, &id), expected);

    // The first attempt after that starts over: its session was not in the way
    // for as long as nobody used it.
    defer(&store, &id, 9000);
    let due = row(&store, &id);
    assert_eq!((due.reason.as_str(), due.attempts), ("recent_writes", 1));
    assert_eq!((due.first_at, due.last_at), (t(9000), t(9000)));
    defer(&store, &id, 9100);
    assert_eq!(row(&store, &id).first_at, t(9000));
}

#[test]
fn a_newer_main_does_not_end_the_wait() {
    let (_env, store, id) = behind();
    let newer = |to: char, at: u64| {
        let rev = row(&store, &id).rev;
        let retarget = PendingChange::Retarget {
            rev,
            head: head(to),
            tree: tree(to),
            from: base('1'),
            keep_backoff: false,
        };
        assert!(change(&store, &id, retarget, at));
        row(&store, &id)
    };
    wait(&store, &id, 30);
    let idle = newer('3', 40);
    assert_eq!((idle.reason.as_str(), idle.attempts), (SESSION_IDLE, 0));
    assert_eq!((idle.head, idle.first_at), (Some(hex('3')), t(20)));

    let to_deps = PendingChange::ToDeps {
        rev: idle.rev,
        to_deps: Some(deps('b')),
    };
    assert!(change(&store, &id, to_deps, 50));
    let idle = row(&store, &id);
    assert_eq!(idle.reason, SESSION_IDLE);
    assert_eq!(idle.to_deps, Some(deps('b')));

    // Any other row has a fresh target to go to, as ever.
    defer(&store, &id, 60);
    assert_eq!(newer('4', 70).reason, "pending");
}

/// Puts the session's move off until its next use.
fn wait(store: &Store, id: &SessionId, at: u64) {
    let RebasePending { rev, attempts, .. } = row(store, id);
    assert!(change(store, id, PendingChange::Idle { rev, attempts }, at));
}

/// The use may have nothing to move, and then writes nothing.
#[test]
fn a_use_makes_the_move_due() {
    let (_env, store, id) = behind();
    defer(&store, &id, 30);
    let tried = row(&store, &id);
    assert_eq!(store.end_idle(&id, t(40)).unwrap(), 0);
    assert_eq!(row(&store, &id), tried);

    wait(&store, &id, 50);
    let idle = row(&store, &id);
    assert_eq!(store.end_idle(&id, t(9000)).unwrap(), 1);
    let due = RebasePending {
        reason: "pending".into(),
        first_at: t(9000),
        last_at: t(9000),
        ..idle
    };
    assert_eq!(row(&store, &id), due);
}

/// Gives the session's row at a revision the target of a publish or a push.
type Land<'a> = &'a dyn Fn(&Store, &SessionId, u64) -> strata_store::Result<bool>;

/// What a publish of the session lands, or a push replays, is due at once, and
/// since then.
#[test]
fn a_publish_or_a_replay_ends_the_wait() {
    let (head, tree) = (hex('5'), hex('6'));
    let publish = |store: &Store, id: &SessionId, rev: u64| {
        let landed = Some((head.as_str(), tree.as_str()));
        store.promote_pending(id, &app(), rev, 1, landed, "pending", t(9000))
    };
    let replay = |store: &Store, id: &SessionId, _: u64| {
        let plan = ReplayPlan {
            session: id.clone(),
            planned_head: head.clone(),
            planned_tree: tree.clone(),
        };
        store.plan_replay(&app(), &[plan], t(8000))?;
        store.settle_planned(id, &app(), &head, true, t(9000))
    };
    let ways: [Land; 2] = [&publish, &replay];
    for land in ways {
        let (_env, store, id) = behind();
        wait(&store, &id, 30);
        let rev = row(&store, &id).rev;
        assert!(land(&store, &id, rev).unwrap());
        let due = row(&store, &id);
        assert_eq!(due.head.as_deref(), Some(head.as_str()));
        assert_eq!((due.reason.as_str(), due.first_at), ("pending", t(9000)));
    }
}

/// Whether the session could be closed now: what keeps it open, if not.
fn close(store: &Store, id: &SessionId) -> Vec<serde_json::Value> {
    let rows = store.rebase_pending(Some(id)).unwrap();
    let proved: Vec<PendingKey> = rows.iter().map(PendingKey::of).collect();
    match store.set_removing_if_unchanged(id, Lifecycle::Active, &proved, t(60)) {
        Ok(IfUnchanged::Removing) => Vec::new(),
        Ok(IfUnchanged::Reopened(items)) => items,
        other => panic!("{other:?}"),
    }
}

/// Only a use of the session would bring main's new dependencies, and a session
/// that is closed is not used again. Its own proposal stays without it once it
/// is on main, but a draft of it would be lost.
#[test]
fn a_session_that_waits_for_its_use_can_be_closed() {
    let propose = |store: &Store, origin: Option<&SessionId>, landed: bool| {
        let proposal = NewProposal {
            repo: app(),
            origin: origin.cloned(),
            from: deps('a'),
            from_inputs: "0".repeat(64),
            from_head: Some(head('1')),
            to: deps('b'),
            to_inputs: "1".repeat(64),
            tree: landed.then(|| tree('2')),
            head: landed.then(|| head('2')),
        };
        store.record_proposal(&proposal, None, t(25)).unwrap();
    };
    for own in [false, true] {
        let (_env, store, id) = behind();
        propose(&store, own.then_some(&id), true);
        let open = close(&store, &id);
        assert_eq!((open.len(), &open[0]["code"]), (1, &json!("deps_pending")));
        assert_eq!(open[0]["own"], own);
        wait(&store, &id, 30);
        assert_eq!(close(&store, &id), Vec::<serde_json::Value>::new());
    }

    let (_env, store, id) = behind();
    propose(&store, Some(&id), false);
    wait(&store, &id, 30);
    let open = close(&store, &id);
    assert_eq!(
        (open.len(), &open[0]["state"]),
        (1, &json!("awaiting_publish"))
    );
}

#[test]
fn only_a_committed_target_can_wait() {
    let (_env, store, id) = behind();
    let rev = row(&store, &id).rev;
    assert!(store.drop_pending(&id, &app(), rev).unwrap());
    let idle = PendingChange::Idle { rev, attempts: 0 };
    assert!(!change(&store, &id, idle, 30));
    assert!(store.rebase_pending_of(&id, &app()).unwrap().is_none());
}
