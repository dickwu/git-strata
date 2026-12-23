//! store.md "Schema v10": a fork from the commit that opens it to the gc that
//! forgets it, and how little of its parent and snapshot it needs.
mod support;

use std::time::SystemTime;

use strata_store::*;
use strata_types::{BaseGen, CheckpointId, Code};
use support::fork::*;
use support::snap::*;
use support::world::{orphans, t};
use support::*;

fn lifecycle(s: &Store, id: &str) -> Lifecycle {
    s.session(&session_id(id)).unwrap().unwrap().lifecycle
}

#[test]
fn a_fork_is_ready_once_every_tracked_repo_has_its_own_checkpoint() {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);

    let open = create(&env, &s, "bbbbbbbb").unwrap();
    assert_eq!(open.state, ForkState::Creating);
    assert_eq!(lifecycle(&s, "bbbbbbbb"), Lifecycle::Creating);
    assert_eq!(
        (&open.parent, &open.snapshot),
        (&seen.manifest.id, &snap("aaaaaaaa"))
    );
    let row = |repo: &str, head, tracked| ForkRepo {
        tracked,
        head: oid(head),
        base: base(repo, '1'),
        parent_generation: 1,
        parent_checkpoint: tracked.then(|| CheckpointId::try_from(1u64).unwrap()),
        ref_name: "refs/strata/pins/s-bbbbbbbb".into(),
        checkpoint: None,
    };
    assert_eq!(open.repos[&name("app")], row("app", 'c', true));
    assert_eq!(open.repos[&name("lib")], row("lib", 'd', false));

    s.finish_fork(&session_id("bbbbbbbb"))
        .expect_err("app has no checkpoint yet");
    assert_eq!(lifecycle(&s, "bbbbbbbb"), Lifecycle::Creating);

    let cp = copy_state(&s, "bbbbbbbb");
    s.set_fork_checkpoint(&session_id("bbbbbbbb"), &name("app"), cp)
        .unwrap();
    let whole = s.finish_fork(&session_id("bbbbbbbb")).unwrap();
    assert_eq!(whole.state, ForkState::Ready);
    assert_eq!(whole.repos[&name("app")].checkpoint, Some(cp));
    assert_eq!(whole.repos[&name("lib")].checkpoint, None);
    assert_eq!(lifecycle(&s, "bbbbbbbb"), Lifecycle::Active);
    assert_eq!(s.fork_of(&session_id("bbbbbbbb")).unwrap(), Some(whole));
    assert_eq!(s.fork_of(&seen.manifest.id).unwrap(), None);
}

#[test]
fn forks_of_one_snapshot_are_listed_by_parent() {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    for id in ["cccccccc", "bbbbbbbb"] {
        fork(&env, &s, id);
    }
    let ids = |found: Vec<ForkRecord>| -> Vec<String> {
        found.into_iter().map(|f| f.session.to_string()).collect()
    };
    let parent = &seen.manifest.id;
    assert_eq!(
        ids(s.forks_of(parent).unwrap()),
        ["s-bbbbbbbb", "s-cccccccc"]
    );
    assert!(s.forks_of(&session_id("bbbbbbbb")).unwrap().is_empty());

    advance(
        &s,
        &session_id("cccccccc"),
        Lifecycle::Active,
        Lifecycle::Removing,
    );
    let fixed = |id: &str| {
        let all = s.fixed_bases().unwrap();
        (all.is_fork(&session_id(id)), all.is_fixed(&session_id(id)))
    };
    assert_eq!(fixed("cccccccc"), (true, true), "until it is removed");
    assert_eq!(fixed("bbbbbbbb"), (true, true));
    assert!(!s.fixed_bases().unwrap().is_fork(parent));
    assert!(s.fixed_bases().unwrap().is_fixed(parent));
    advance(
        &s,
        &session_id("cccccccc"),
        Lifecycle::Removing,
        Lifecycle::Removed,
    );
    assert_eq!(fixed("cccccccc"), (false, false));
    advance(
        &s,
        &session_id("bbbbbbbb"),
        Lifecycle::Active,
        Lifecycle::Removing,
    );
    assert_eq!(fixed("bbbbbbbb"), (true, true));
    let after = s.fixed_bases().unwrap();
    assert!(!after.is_fixed(parent), "nothing is left to merge into it");

    let e = s.refuse_fork(&session_id("bbbbbbbb"), "no").unwrap_err();
    assert_reason(&e, Code::InvalidInput, "fork_candidate");
    s.refuse_fork(parent, "no").unwrap();
    assert_eq!(s.forks_of(parent).unwrap().len(), 2, "until gc");
}

/// What a parent is held for is that its forks can come back. Once it stands
/// on another commit or tree in one repo, none of them can.
#[test]
fn a_parent_that_left_the_shared_base_is_not_held() {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    let (id, made) = (&seen.manifest.id, fork(&env, &s, "bbbbbbbb").session);
    let held = || {
        let all = s.fixed_bases().unwrap();
        (all.is_fork(&made), all.is_fixed(id))
    };
    let other_deps = BaseGen {
        deps: deps_id('b'),
        ..base("app", '1')
    };
    register(&s, &other_deps, 5);
    move_to(&s, &seen, &other_deps, 'c');
    assert_eq!(held(), (true, true), "the same files on other dependencies");

    move_to(&s, &seen, &base("app", '1'), 'e');
    assert_eq!(held(), (true, false), "another commit of the same tree");
    move_to(&s, &seen, &base("app", '1'), 'c');
    assert_eq!(held(), (true, true));
    register(&s, &base("app", '2'), 6);
    move_to(&s, &seen, &base("app", '2'), 'c');
    assert_eq!(held(), (true, false), "another tree");
}

/// A move to a newer main can have begun before the fork was made. It ends
/// where it would take the parent away from the base they share.
#[test]
fn a_move_that_began_before_the_fork_stops_at_the_swap() {
    use MoveActivityPolicy::{Agent, Auto};
    let (old, new) = (base("app", '1'), base("app", '2'));
    // What comes of the swap to `to` and `head`, while a move to the commit `e`
    // of main waits.
    let swaps = |to: &BaseGen, head, policy| {
        let env = env();
        let s = env.open();
        let seen = parent(&env, &s);
        let (id, app) = (&seen.manifest.id, name("app"));
        register(&s, &new, 5);
        assert!(
            s.enroll_main(id, &app, &old, &oid('e'), &new.tree, None, t(15))
                .unwrap()
        );
        let stage = seen.manifest.root.join("stage");
        let baseline = MoveBaseline {
            scope: ActivityScope::default(),
            m0_ns: 1,
            t0_ns: 2,
            root_names: Vec::new(),
            entries: 0,
        };
        let (head, baseline) = (oid(head), Some(&baseline));
        let n = s
            .begin_move_with_policy(id, &app, to, &head, &stage, t(20), baseline, policy)
            .unwrap();
        fork(&env, &s, "bbbbbbbb");
        let set = |to, conflicts| {
            s.set_move_state(id, &app, n, MoveState::Preparing, to, conflicts, t(21))
        };
        let swapping = set(MoveState::Swapping, Some(&[]));
        if swapping.is_err() {
            assert!(set(MoveState::Abandoned, None).unwrap(), "not swapped");
        }
        swapping
    };

    let e = swaps(&new, 'e', Auto).unwrap_err();
    assert_reason(&e, Code::Busy, "held_by_forks");
    // Other dependencies keep the base, what somebody asks for is not held, and
    // another commit than the one that waits is the session's own publish.
    for (to, head, policy) in [(&old, 'c', Auto), (&new, 'e', Agent), (&new, 'f', Auto)] {
        assert!(swaps(to, head, policy).unwrap(), "{head} {policy:?}");
    }
}

#[test]
fn only_a_ready_snapshot_in_its_time_can_be_forked() {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    let from = snap("aaaaaaaa");
    let m = manifest(&env, &s, &from, "bbbbbbbb");
    let at = |id: &str, secs| s.create_fork(&m, &snap(id), &pin(&m.id), t(secs), None);
    let refused = |r: Result<ForkRecord>, reason| {
        assert_reason(&r.unwrap_err(), Code::InvalidInput, reason);
        assert!(s.session(&m.id).unwrap().is_none(), "nothing was written");
    };

    refused(at("zzzzzzzz", 110), "no_such_snapshot");
    s.begin_snapshot(&request("cccccccc", &seen), &seen)
        .unwrap();
    refused(at("cccccccc", 110), "snapshot_state");
    refused(at("aaaaaaaa", 200), "snapshot_expired");
    release(&s, "aaaaaaaa", ReleaseReason::Dropped, 300);
    refused(at("aaaaaaaa", 110), "snapshot_state");
}

#[test]
fn a_fork_starts_exactly_where_its_snapshot_was() {
    let env = env();
    let s = env.open();
    parent(&env, &s);
    let from = snap("aaaaaaaa");
    let same = manifest(&env, &s, &from, "bbbbbbbb");
    let refused = |m: &strata_types::SessionManifest| {
        let e = s
            .create_fork(m, &from, &pin(&m.id), t(110), None)
            .unwrap_err();
        assert_reason(&e, Code::InvalidInput, "fork_manifest");
        assert!(s.session(&m.id).unwrap().is_none());
    };

    let mut fewer = same.clone();
    fewer.repos.remove(&name("lib"));
    refused(&fewer);
    let mut moved = same.clone();
    moved.repos.get_mut(&name("app")).unwrap().head = oid('e');
    refused(&moved);
    let mut tracked = same.clone();
    tracked.repos.get_mut(&name("lib")).unwrap().tracked = true;
    refused(&tracked);
    register(&s, &base("app", '2'), 2);
    let mut rebased = same.clone();
    rebased.repos.get_mut(&name("app")).unwrap().base = base("app", '2');
    refused(&rebased);

    s.create_fork(&same, &from, &pin(&same.id), t(110), None)
        .unwrap();
}

#[test]
fn a_fork_holds_its_snapshot_until_it_is_ready_or_has_failed() {
    let env = env();
    let s = env.open();
    parent(&env, &s);
    let from = snap("aaaaaaaa");
    let holds = || s.snapshot_holds(&from).unwrap();
    for id in ["bbbbbbbb", "cccccccc"] {
        create(&env, &s, id).unwrap();
    }
    let building = |id: &str| SnapshotHold::Fork {
        session: session_id(id),
    };
    assert_eq!(holds(), [building("bbbbbbbb"), building("cccccccc")]);
    let e = s.begin_release(&from, ReleaseReason::Expired).unwrap_err();
    assert_reason(&e, Code::Busy, "snapshot_held");
    assert_eq!(
        detail(&e, "held_by").unwrap()[0],
        serde_json::json!({ "kind": "fork", "session": "s-bbbbbbbb" })
    );

    let cp = copy_state(&s, "bbbbbbbb");
    s.set_fork_checkpoint(&session_id("bbbbbbbb"), &name("app"), cp)
        .unwrap();
    s.finish_fork(&session_id("bbbbbbbb")).unwrap();
    assert_eq!(holds(), [building("cccccccc")]);
    advance(
        &s,
        &session_id("cccccccc"),
        Lifecycle::Creating,
        Lifecycle::Unknown,
    );
    assert_eq!(holds(), []);
    s.begin_release(&from, ReleaseReason::Expired).unwrap();
}

/// The parent and the snapshot are gone from the store. What the fork started
/// from is still there, row, directory and content, until the fork goes too.
#[test]
fn a_fork_outlives_its_parent_and_its_snapshot() {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    let made = fork(&env, &s, "bbbbbbbb");
    let cp = made.repos[&name("app")].checkpoint.unwrap();
    release(&s, "aaaaaaaa", ReleaseReason::Dropped, 300);
    remove(&s, &seen.manifest.id);
    for repo in ["app", "lib"] {
        register(&s, &base(repo, '9'), 9);
    }
    s.arm(Seam::AgeFloor { secs: 0 });
    let collect = || {
        let report = s.gc(K0).unwrap();
        assert!(report.error.is_none(), "{report:?}");
        for repo in ["app", "lib"] {
            assert!(s.gc_repo(&name(repo), K0).unwrap().error.is_none());
        }
        assert_eq!(orphans(&env), [""; 0]);
        report
    };

    let report = collect();
    assert_eq!((report.sessions, report.blobs), (1, 0), "{report:?}");
    assert!(s.session(&seen.manifest.id).unwrap().is_none());
    assert!(s.snapshot(&snap("aaaaaaaa")).unwrap().is_none());
    assert_eq!(s.fork_of(&made.session).unwrap(), Some(made.clone()));
    let state = s.checkpoint(&made.session, cp).unwrap();
    let strata_types::EntryKind::Added { blob } = &state.entries[0].kind else {
        panic!("{state:?}");
    };
    s.verify_blob(blob).unwrap();
    for repo in ["app", "lib"] {
        let g = base(repo, '1');
        assert!(s.has_base_gen(&g).unwrap() && s.base_dir(&g).join("f").exists());
        assert!(s.deps_set(&g.repo, &g.deps).unwrap().is_some());
    }

    remove(&s, &made.session);
    let report = collect();
    assert_eq!((report.sessions, report.blobs), (1, 1), "{report:?}");
    assert_eq!(s.fork_of(&made.session).unwrap(), None);
    assert!(!s.has_base_gen(&base("app", '1')).unwrap());
}

#[test]
fn the_archiver_takes_a_removed_fork() {
    let env = env();
    let s = env.open();
    parent(&env, &s);
    let made = fork(&env, &s, "bbbbbbbb");
    remove(&s, &made.session);
    let cfg = ArchiveConfig {
        retention_secs: 0,
        compact: false,
        ..ArchiveConfig::default()
    };
    let report = s
        .archive_cold_sessions(&cfg, t(1_000_000), &|| false)
        .unwrap();
    assert_eq!(report.archived_sessions, 1, "{report:?}");
    assert_eq!(orphans(&env), [""; 0]);
    assert!(s.session(&made.session).unwrap().is_none());
    assert_eq!(s.fork_of(&made.session).unwrap(), None);
    let kept = s.get_archived_session(&made.session).unwrap().unwrap();
    assert_eq!(kept.manifest.ticket.as_deref(), Some("try-1"));
}

/// The store refuses what no caller of the API can ask for: a fork of
/// anything but a ready snapshot, a changed start, a second verdict.
#[test]
fn triggers_refuse_every_other_change() {
    let env = env();
    let s = env.open();
    parent(&env, &s);
    fork(&env, &s, "bbbbbbbb");
    create(&env, &s, "cccccccc").unwrap();
    let other = copy_state(&s, "cccccccc").get();
    session(&env, &s, "dddddddd");
    let (c, _) = raw(&env.db(), false);
    for sql in [
        // only a session being created is a fork, and of its snapshot's session
        "INSERT INTO forks (session, parent, snapshot, state, created_ns) VALUES ('s-dddddddd', 's-aaaaaaaa', 'snap-aaaaaaaa', 'creating', 1)",
        "INSERT INTO forks (session, parent, snapshot, state, created_ns) VALUES ('s-zzzzzzzz', 's-aaaaaaaa', 'snap-aaaaaaaa', 'creating', 1)",
        // where it started never changes, and its verdict is final
        "UPDATE forks SET parent = 's-dddddddd' WHERE session = 's-cccccccc'",
        "UPDATE forks SET snapshot = 'snap-zzzzzzzz' WHERE session = 's-cccccccc'",
        "UPDATE forks SET state = 'ready' WHERE session = 's-cccccccc'",
        "UPDATE forks SET state = 'creating' WHERE session = 's-bbbbbbbb'",
        "UPDATE forks SET created_ns = created_ns + 1 WHERE session = 's-bbbbbbbb'",
        "UPDATE fork_repos SET head = 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee' WHERE session = 's-cccccccc' AND repo = 'app'",
        "UPDATE fork_repos SET base_tree = '2222222222222222222222222222222222222222' WHERE session = 's-cccccccc'",
        // a checkpoint of its own, of that repo, once, while it is made
        "UPDATE fork_repos SET checkpoint = 77 WHERE session = 's-cccccccc' AND repo = 'app'",
        "UPDATE fork_repos SET checkpoint = 1 WHERE session = 's-cccccccc' AND repo = 'lib'",
        "UPDATE fork_repos SET checkpoint = NULL WHERE session = 's-bbbbbbbb' AND repo = 'app'",
        "UPDATE fork_repos SET checkpoint = checkpoint WHERE session = 's-bbbbbbbb' AND repo = 'app'",
        "DELETE FROM fork_repos",
        "DELETE FROM forks",
    ] {
        let e = c.execute(sql, ()).expect_err(sql);
        assert!(!e.to_string().is_empty());
    }
    let sql = "UPDATE fork_repos SET checkpoint = ?1 WHERE session = 's-cccccccc' AND repo = 'app'";
    assert_eq!(c.execute(sql, [i64::try_from(other).unwrap()]).unwrap(), 1);
    drop(c);

    // gc may not take a checkpoint a fork names before the fork itself
    let (c, _) = raw(&env.db(), true);
    c.execute(
        "DELETE FROM overlay_entries WHERE session = 's-bbbbbbbb'",
        (),
    )
    .unwrap();
    for sql in [
        "DELETE FROM checkpoints WHERE session = 's-bbbbbbbb'",
        "DELETE FROM forks WHERE session = 's-bbbbbbbb'",
    ] {
        c.execute(sql, ()).expect_err(sql);
    }
}

#[test]
fn the_api_refuses_a_session_that_is_not_a_fork() {
    let env = env();
    let s = env.open();
    let seen = parent(&env, &s);
    let id = &seen.manifest.id;
    let cp = CheckpointId::try_from(1u64).unwrap();
    let e = s.set_fork_checkpoint(id, &name("app"), cp).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "not_a_fork");
    let e = s.finish_fork(id).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "not_a_fork");
    assert!(
        s.snapshot(&snap("aaaaaaaa"))
            .unwrap()
            .unwrap()
            .startable(t(150))
            .is_ok()
    );
    let late = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
    let e = late.startable(SystemTime::now()).unwrap_err();
    assert_reason(&e, Code::InvalidInput, "snapshot_expired");
}
