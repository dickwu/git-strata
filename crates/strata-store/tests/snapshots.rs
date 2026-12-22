//! store.md "Schema v9": the life of a snapshot, from the pins of an open
//! capture to a released record.
mod support;

use std::collections::BTreeMap;

use serde_json::json;
use strata_store::*;
use strata_types::{Batch, CheckpointId, Code, ReleaseGroup, SnapshotRepo, WorkspaceState};
use support::snap::*;
use support::world::{rp, t};
use support::*;

fn all(s: &Store) -> Vec<String> {
    let found = s.snapshots(None, true).unwrap();
    found.iter().map(|r| r.request.id.to_string()).collect()
}

fn publish(s: &Store, seen: &SessionRecord, cp: CheckpointId) -> u64 {
    let group = ReleaseGroup {
        id: 0,
        batches: vec![Batch {
            session: seen.manifest.id.clone(),
            repo: name("app"),
            checkpoint: cp,
            paths: vec![rp("f")],
        }],
    };
    s.record_publish(&group, t(60)).unwrap()
}

#[test]
fn a_manifest_shows_only_once_the_capture_verified() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");

    let open = s
        .begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    assert_eq!(open.state, SnapshotState::Capturing);
    assert_eq!(open.manifest, None, "nothing to read before the verdict");
    let pin = |repo: &str, head| SnapshotPin {
        base: base(repo, '1'),
        checkpoint: None,
        ref_name: "refs/strata/snapshots/snap-aaaaaaaa".into(),
        oid: oid(head),
    };
    let pins = BTreeMap::from([
        (name("app"), pin("app", 'c')),
        (name("lib"), pin("lib", 'd')),
    ]);
    assert_eq!(open.pins, pins);
    assert_eq!(s.snapshot(&snap("aaaaaaaa")).unwrap(), Some(open));

    let repos = repos(&seen, cp);
    let done = s
        .finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &repos)
        .unwrap();
    assert_eq!(done.state, SnapshotState::Ready);
    let manifest = done.manifest.clone().unwrap();
    assert_eq!(manifest.repos, repos);
    assert_eq!(manifest.capture, capture());
    assert_eq!(manifest.note.as_deref(), Some("before the refactor"));
    assert!(!manifest.is_complete(), "lib has changes nobody captured");
    assert_eq!(done.pins[&name("app")].checkpoint, Some(cp));
    assert_eq!(done.pins[&name("lib")].checkpoint, None);
    assert!(!done.is_expired(t(199)) && done.is_expired(t(200)));

    s.close().unwrap();
    let s = env.open();
    assert_eq!(s.snapshot(&snap("aaaaaaaa")).unwrap(), Some(done));
}

#[test]
fn begin_refuses_a_session_that_is_not_what_the_caller_read() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let req = request("aaaaaaaa", &seen);

    let late = SnapshotRequest {
        expires: req.created,
        ..req.clone()
    };
    let e = s.begin_snapshot(&late, &seen).unwrap_err();
    assert_code(&e, Code::InvalidInput);
    assert_eq!(detail(&e, "field"), Some(&json!("expires")));
    let blank = SnapshotRequest {
        note: Some(String::new()),
        ..req.clone()
    };
    assert_reason(
        &s.begin_snapshot(&blank, &seen).unwrap_err(),
        Code::InvalidInput,
        "note",
    );
    let other = session(&env, &s, "bbbbbbbb");
    let e = s.begin_snapshot(&req, &other).unwrap_err();
    assert_eq!(detail(&e, "field"), Some(&json!("session")));

    // a repo joined after the caller read the session
    register(&s, &base("web", '1'), 1);
    let web = WorkspaceState {
        base: base("web", '1'),
        head: oid('e'),
        path: seen.manifest.root.join("web"),
        tracked: true,
    };
    let added = BTreeMap::from([(name("web"), web)]);
    s.add_workspaces(&seen.manifest.id, &added, &BTreeMap::new())
        .unwrap();
    let e = s.begin_snapshot(&req, &seen).unwrap_err();
    assert_reason(&e, Code::Busy, "session_changed");
    assert_eq!(detail(&e, "repos"), Some(&json!(["web"])));

    // a workspace moved after that
    let seen = s.session(&seen.manifest.id).unwrap().unwrap();
    register(&s, &base("app", '2'), 2);
    move_to(&s, &seen, &base("app", '2'), 'e');
    let e = s.begin_snapshot(&req, &seen).unwrap_err();
    assert_eq!(detail(&e, "repos"), Some(&json!(["app"])));

    let seen = s.session(&seen.manifest.id).unwrap().unwrap();
    advance(
        &s,
        &seen.manifest.id,
        Lifecycle::Active,
        Lifecycle::Removing,
    );
    let e = s.begin_snapshot(&req, &seen).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "lifecycle");
    advance(
        &s,
        &seen.manifest.id,
        Lifecycle::Removing,
        Lifecycle::Removed,
    );
    assert_reason(
        &s.begin_snapshot(&req, &seen).unwrap_err(),
        Code::InvalidInput,
        "lifecycle",
    );
    assert!(all(&s).is_empty(), "a refusal leaves nothing behind");
}

#[test]
fn a_session_that_moved_during_the_capture_gets_no_manifest() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    register(&s, &base("app", '2'), 2);
    move_to(&s, &seen, &base("app", '2'), 'e');

    let e = s
        .finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &repos(&seen, cp))
        .unwrap_err();
    assert_reason(&e, Code::Busy, "session_changed");
    let now = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
    assert_eq!((now.state, now.manifest), (SnapshotState::Capturing, None));

    // Reading the session again does not help: the pins are of the old base.
    let moved = s.session(&seen.manifest.id).unwrap().unwrap();
    let cp = checkpoint(&s, &moved, b"edited");
    let e = s
        .finish_snapshot(&snap("aaaaaaaa"), &moved, &capture(), &repos(&moved, cp))
        .unwrap_err();
    assert_reason(&e, Code::InvalidInput, "snapshot_manifest");
}

#[test]
fn a_manifest_that_is_not_what_was_pinned_is_refused() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    let good = repos(&seen, cp);
    let with = |repo: &str, edit: fn(&mut SnapshotRepo)| {
        let mut m = good.clone();
        edit(m.get_mut(&name(repo)).unwrap());
        m
    };
    let without_lib: BTreeMap<_, _> = good
        .clone()
        .into_iter()
        .filter(|(r, _)| *r != name("lib"))
        .collect();
    let bad = [
        ("a repo is missing", without_lib),
        ("another commit", with("app", |r| r.head = oid('9'))),
        ("another base", with("lib", |r| r.base = base("lib", '9'))),
        ("another generation", with("app", |r| r.generation += 1)),
        (
            "a tracked repo as a sibling",
            with("app", |r| {
                r.tracked = false;
                r.checkpoint = None;
            }),
        ),
        (
            "a tracked repo without a checkpoint",
            with("app", |r| r.checkpoint = None),
        ),
    ];
    for (what, manifest) in bad {
        let e = s
            .finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &manifest)
            .expect_err(what);
        assert_reason(&e, Code::InvalidInput, "snapshot_manifest");
    }
    // A checkpoint that does not exist is stopped by the store itself.
    let nowhere = repos(&seen, CheckpointId::try_from(77u64).unwrap());
    s.finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &nowhere)
        .unwrap_err();
    let now = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
    assert_eq!((now.state, now.manifest), (SnapshotState::Capturing, None));

    s.finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &good)
        .unwrap();
    let e = s
        .finish_snapshot(&snap("aaaaaaaa"), &seen, &capture(), &good)
        .unwrap_err();
    assert_reason(&e, Code::InvalidInput, "snapshot_state");
    let e = s
        .finish_snapshot(&snap("zzzzzzzz"), &seen, &capture(), &good)
        .unwrap_err();
    assert_reason(&e, Code::InvalidInput, "no_such_snapshot");
}

#[test]
fn a_release_has_two_steps_and_can_be_repeated() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    let done = ready(&s, "aaaaaaaa", &seen, cp);
    let id = snap("aaaaaaaa");

    let e = s.finish_release(&id, t(300)).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "snapshot_state");
    let first = s.begin_release(&id, ReleaseReason::Dropped).unwrap();
    assert_eq!(first.state, SnapshotState::Releasing);
    assert_eq!(first.pins, done.pins, "the pins outlive the refs");
    let again = s.begin_release(&id, ReleaseReason::Expired).unwrap();
    assert_eq!(again, first, "the first reason stays");

    let gone = s.finish_release(&id, t(300)).unwrap();
    assert_eq!(gone.state, SnapshotState::Released);
    assert_eq!(gone.reason, Some(ReleaseReason::Dropped));
    assert_eq!(gone.released, Some(t(300)));
    assert!(gone.pins.is_empty());
    assert_eq!(gone.manifest, done.manifest, "the record stays readable");
    assert_eq!(s.finish_release(&id, t(400)).unwrap(), gone);
    assert_eq!(s.begin_release(&id, ReleaseReason::Failed).unwrap(), gone);
    assert!(!gone.is_expired(t(999)));

    let e = s
        .begin_release(&snap("zzzzzzzz"), ReleaseReason::Dropped)
        .unwrap_err();
    assert_reason(&e, Code::InvalidInput, "no_such_snapshot");
}

#[test]
fn an_unfinished_publish_holds_what_it_reads() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let (used, unused) = (
        checkpoint(&s, &seen, b"used"),
        checkpoint(&s, &seen, b"unused"),
    );
    ready(&s, "aaaaaaaa", &seen, used);
    ready(&s, "bbbbbbbb", &seen, unused);
    let id = publish(&s, &seen, used);
    let phase = |from, to| assert!(s.set_publish_phase(id, from, to, None, t(61)).unwrap());

    for (from, held) in [(None, "running"), (Some(PublishPhase::Running), "unknown")] {
        if let Some(from) = from {
            phase(from, PublishPhase::Unknown);
        }
        let e = s
            .begin_release(&snap("aaaaaaaa"), ReleaseReason::Expired)
            .unwrap_err();
        assert_reason(&e, Code::Busy, "snapshot_held");
        let why = json!([{ "kind": "publish", "id": id, "phase": held }]);
        assert_eq!(detail(&e, "held_by"), Some(&why));
        let now = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
        assert_eq!((now.state, now.reason), (SnapshotState::Ready, None));
    }
    assert!(s.snapshot_holds(&snap("bbbbbbbb")).unwrap().is_empty());
    release(&s, "bbbbbbbb", ReleaseReason::Dropped, 300);

    phase(PublishPhase::Unknown, PublishPhase::Done);
    release(&s, "aaaaaaaa", ReleaseReason::Dropped, 300);
}

#[test]
fn an_unknown_move_or_session_holds_a_snapshot() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    ready(&s, "aaaaaaaa", &seen, cp);
    let (id, app) = (seen.manifest.id.clone(), name("app"));
    let holds = || s.snapshot_holds(&snap("aaaaaaaa")).unwrap();

    let staging = seen.manifest.root.join("stage");
    let to = base("app", '1');
    let n = s
        .begin_move(&id, &app, &to, &oid('e'), &staging, t(20))
        .unwrap();
    let moving = |state: &str| {
        vec![SnapshotHold::Move {
            repo: app.clone(),
            generation: n,
            state: state.into(),
        }]
    };
    assert_eq!(holds(), moving("preparing"));
    assert!(
        s.set_move_state(
            &id,
            &app,
            n,
            MoveState::Preparing,
            MoveState::Swapping,
            Some(&[]),
            t(21)
        )
        .unwrap()
    );
    s.fail_move(&id, &app, n, &json!({ "step": "swap" }), t(22))
        .unwrap();
    assert_eq!(holds(), moving("unknown"));
    let e = s
        .begin_release(&snap("aaaaaaaa"), ReleaseReason::Dropped)
        .unwrap_err();
    assert_reason(&e, Code::Busy, "snapshot_held");
    s.resolve_move(&id, &app, n, false, t(23)).unwrap();
    assert_eq!(holds(), vec![]);

    advance(&s, &id, Lifecycle::Active, Lifecycle::Removing);
    assert_eq!(holds(), vec![], "a removal is not an unknown outcome");
    advance(&s, &id, Lifecycle::Removing, Lifecycle::Unknown);
    let unknown = SnapshotHold::Session {
        lifecycle: "unknown".into(),
    };
    assert_eq!(holds(), vec![unknown]);
}

/// Only an active session can settle an unknown move. Waiting for one of a
/// removed session would keep the snapshot, and all it pins, for good.
#[test]
fn an_unknown_move_stops_holding_once_its_session_is_removed() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    ready(&s, "aaaaaaaa", &seen, cp);
    let (id, app) = (seen.manifest.id.clone(), name("app"));
    let staging = seen.manifest.root.join("stage");
    let n = s
        .begin_move(&id, &app, &base("app", '1'), &oid('e'), &staging, t(20))
        .unwrap();
    let (from, to) = (MoveState::Preparing, MoveState::Swapping);
    assert!(
        s.set_move_state(&id, &app, n, from, to, Some(&[]), t(21))
            .unwrap()
    );
    s.fail_move(&id, &app, n, &json!({ "step": "swap" }), t(22))
        .unwrap();
    let holds = || s.snapshot_holds(&snap("aaaaaaaa")).unwrap().len();
    assert_eq!(holds(), 1);

    advance(&s, &id, Lifecycle::Active, Lifecycle::Removing);
    assert_eq!(holds(), 1, "the removal may still fail");
    advance(&s, &id, Lifecycle::Removing, Lifecycle::Removed);
    let intents = s.move_intents(&id).unwrap();
    assert_eq!(intents.last().unwrap().state, MoveState::Unknown);
    assert_eq!(holds(), 0);
    release(&s, "aaaaaaaa", ReleaseReason::Expired, 300);
}

#[test]
fn a_capture_nobody_could_use_is_given_up_whatever_is_unfinished() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    advance(
        &s,
        &seen.manifest.id,
        Lifecycle::Active,
        Lifecycle::Removing,
    );
    advance(
        &s,
        &seen.manifest.id,
        Lifecycle::Removing,
        Lifecycle::Unknown,
    );
    let gone = release(&s, "aaaaaaaa", ReleaseReason::Interrupted, 300);
    assert_eq!(gone.state, SnapshotState::Released);
    assert_eq!(gone.reason, Some(ReleaseReason::Interrupted));
    assert_eq!(gone.manifest, None);
}

#[test]
fn listing_is_newest_first_and_leaves_released_ones_to_all() {
    let env = env();
    let s = env.open();
    let (a, b) = (session(&env, &s, "aaaaaaaa"), session(&env, &s, "bbbbbbbb"));
    for (id, seen, at) in [
        ("aaaaaaaa", &a, 100),
        ("bbbbbbbb", &b, 102),
        ("cccccccc", &a, 101),
    ] {
        let req = SnapshotRequest {
            created: t(at),
            ..request(id, seen)
        };
        s.begin_snapshot(&req, seen).unwrap();
    }
    release(&s, "cccccccc", ReleaseReason::Failed, 300);
    let ids = |session: Option<&SessionRecord>, all| -> Vec<String> {
        let found = s.snapshots(session.map(|r| &r.manifest.id), all).unwrap();
        found.iter().map(|r| r.request.id.to_string()).collect()
    };
    assert_eq!(ids(None, false), ["snap-bbbbbbbb", "snap-aaaaaaaa"]);
    assert_eq!(
        ids(None, true),
        ["snap-bbbbbbbb", "snap-cccccccc", "snap-aaaaaaaa"]
    );
    assert_eq!(ids(Some(&a), false), ["snap-aaaaaaaa"]);
    assert_eq!(ids(Some(&a), true), ["snap-cccccccc", "snap-aaaaaaaa"]);
}

/// The store refuses what no caller of the API can ask for: any other order
/// of states, a changed request, and a pin that goes before its release.
#[test]
fn triggers_refuse_every_other_change() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    ready(&s, "aaaaaaaa", &seen, cp);
    s.begin_snapshot(&request("bbbbbbbb", &seen), &seen)
        .unwrap();
    let (c, _) = raw(&env.db(), false);
    let refused = |sql: &str| {
        let e = c.execute(sql, ()).expect_err(sql);
        assert!(!e.to_string().is_empty());
    };
    for sql in [
        // not captured, or not from an open capture
        "INSERT INTO snapshots (id, session, state, strict, created_ns, expires_ns, scan_started_ns, verified_ns, attempts) VALUES ('snap-cccccccc', 's-aaaaaaaa', 'ready', 0, 1, 2, 1, 1, 1)",
        "INSERT INTO snapshots (id, session, state, strict, created_ns, expires_ns) VALUES ('snap-CCCCCCCC', 's-aaaaaaaa', 'capturing', 0, 1, 2)",
        "INSERT INTO snapshots (id, session, state, strict, created_ns, expires_ns) VALUES ('snap-cccccccc', 's-aaaaaaaa', 'capturing', 0, 2, 2)",
        "INSERT INTO snapshots (id, session, state, strict, created_ns, expires_ns) VALUES ('snap-cccccccc', 's-zzzzzzzz', 'capturing', 0, 1, 2)",
        // the request never changes, nor does a verified capture
        "UPDATE snapshots SET expires_ns = expires_ns + 1 WHERE id = 'snap-aaaaaaaa'",
        "UPDATE snapshots SET strict = 1 WHERE id = 'snap-bbbbbbbb'",
        "UPDATE snapshots SET note = NULL WHERE id = 'snap-aaaaaaaa'",
        "UPDATE snapshots SET attempts = 9 WHERE id = 'snap-aaaaaaaa'",
        "UPDATE snapshot_repos SET uncaptured = '[]' WHERE repo = 'lib'",
        // states only go forward, one step at a time
        "UPDATE snapshots SET state = 'ready', scan_started_ns = 1, verified_ns = 1, attempts = 1 WHERE id = 'snap-bbbbbbbb'",
        "UPDATE snapshots SET state = 'capturing', scan_started_ns = NULL, verified_ns = NULL, attempts = NULL WHERE id = 'snap-aaaaaaaa'",
        "UPDATE snapshots SET state = 'released', release_reason = 'dropped', released_ns = 5 WHERE id = 'snap-aaaaaaaa'",
        "UPDATE snapshots SET state = 'releasing' WHERE id = 'snap-aaaaaaaa'",
        // pins: what a workspace names, no checkpoint of another base, no early end
        "INSERT INTO snapshot_pins (snapshot, session, repo, base_gen, ref_name, ref_oid) SELECT 'snap-aaaaaaaa', session, 'app', base_gen, 'refs/strata/snapshots/x', head FROM workspaces WHERE repo = 'app'",
        "UPDATE snapshot_pins SET ref_oid = 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee' WHERE snapshot = 'snap-bbbbbbbb'",
        "UPDATE snapshot_pins SET checkpoint = 77 WHERE snapshot = 'snap-bbbbbbbb' AND repo = 'app'",
        "UPDATE snapshot_pins SET checkpoint = 1 WHERE snapshot = 'snap-bbbbbbbb' AND repo = 'lib'",
        "UPDATE snapshot_pins SET checkpoint = NULL WHERE snapshot = 'snap-aaaaaaaa' AND repo = 'app'",
        "DELETE FROM snapshot_pins",
        "DELETE FROM snapshot_repos",
        "DELETE FROM snapshots",
    ] {
        refused(sql);
    }
    // the gc gate lets a released record go, never a pin or a live snapshot
    let (c, _) = raw(&env.db(), true);
    for sql in [
        "DELETE FROM snapshot_pins",
        "DELETE FROM snapshots WHERE id = 'snap-bbbbbbbb'",
    ] {
        c.execute(sql, ()).expect_err(sql);
    }
    drop(c);
    assert_eq!(all(&s).len(), 2);
}

/// Whatever a collector believes, the store refuses to delete a base or a
/// checkpoint that a pin names. Each half ends with nothing but the pin naming
/// the row, so the same delete goes through once the snapshot is released.
#[test]
fn a_pin_alone_keeps_a_base_and_a_checkpoint_from_an_open_gc_gate() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let delete = |table: &str, id: i64| {
        let (c, _) = raw(&env.db(), true);
        c.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id])
            .map_err(|e| e.to_string())
    };

    // the base an open capture saw, after the workspace left it
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    register(&s, &base("app", '2'), 2);
    move_to(&s, &seen, &base("app", '2'), 'e');
    let (c, _) = raw(&env.db(), false);
    let pinned = "SELECT base_gen FROM snapshot_pins WHERE repo = 'app'";
    let left: i64 = c.query_row(pinned, (), |r| r.get(0)).unwrap();
    drop(c);
    delete("base_gens", left).unwrap_err();
    release(&s, "aaaaaaaa", ReleaseReason::Failed, 300);
    assert_eq!(delete("base_gens", left), Ok(1));

    // a checkpoint, which has no entries of its own that would keep it
    let seen = s.session(&seen.manifest.id).unwrap().unwrap();
    let empty = strata_types::Checkpoint {
        id: CheckpointId::try_from(999u64).unwrap(),
        session: seen.manifest.id.clone(),
        repo: name("app"),
        base: seen.manifest.repos[&name("app")].base.clone(),
        at: t(50),
        reason: strata_types::CheckpointReason::BeforePublish,
        entries: Vec::new(),
    };
    let cp = s.record_checkpoint(empty).unwrap();
    ready(&s, "bbbbbbbb", &seen, cp);
    let cp = i64::try_from(u64::from(cp)).unwrap();
    delete("checkpoints", cp).unwrap_err();
    release(&s, "bbbbbbbb", ReleaseReason::Dropped, 300);
    assert_eq!(delete("checkpoints", cp), Ok(1));
}
