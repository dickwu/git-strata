//! Checkpoints that share one entry list (store.md §4.4d, §5.8).

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use strata_store::*;
use strata_types::{
    BaseGen, BaseManifest, BlobId, Checkpoint, CheckpointId, CheckpointReason, Code, CommitOid,
    DepsSet, EntryKind, OverlayEntry, RepoName, SessionId, SessionManifest, TreeOid,
    WorkspaceState,
};
use support::world::*;
use support::*;

const GC_ALL: Duration = Duration::ZERO;

fn name(repo: &str) -> RepoName {
    RepoName::try_from(repo.to_string()).unwrap()
}

fn sess(id: &str) -> SessionId {
    SessionId::try_from(id.to_string()).unwrap()
}

fn base(repo: &str, tree: char) -> BaseGen {
    BaseGen {
        repo: name(repo),
        tree: TreeOid::try_from(tree.to_string().repeat(40)).unwrap(),
        deps: gen1().deps,
    }
}

/// Repos `app` and `lib` with two base generations each, and the sessions
/// `s-aaaaaaaa` and `s-bbbbbbbb`.
fn setup() -> (Env, Store) {
    let env = env();
    let s = env.open();
    for repo in ["app", "lib"] {
        let set = DepsSet {
            id: gen1().deps,
            repo: name(repo),
            inputs_hash: "0".repeat(64),
            platform: "darwin-arm64".into(),
            toolchain: "none".into(),
            dirs: vec![],
        };
        s.record_deps_set(&set, DepsOrigin::Empty, None, t(1))
            .unwrap();
        for tree in ['1', '2'] {
            let base = base(repo, tree);
            let manifest = BaseManifest {
                tree: base.tree.clone(),
                entries: BTreeMap::new(),
            };
            s.record_base_gen(&base, &manifest, t(1)).unwrap();
        }
    }
    for id in ["s-aaaaaaaa", "s-bbbbbbbb"] {
        session(&env, &s, id);
    }
    (env, s)
}

/// An active session that tracks `app` and `lib`.
fn session(env: &Env, s: &Store, id: &str) -> SessionId {
    let root = env.root.join("sessions").join(id);
    let repos = ["app", "lib"].map(|repo| {
        let state = WorkspaceState {
            base: base(repo, '1'),
            head: CommitOid::try_from("1".repeat(40)).unwrap(),
            path: root.join(repo),
            tracked: true,
        };
        (name(repo), state)
    });
    let manifest = SessionManifest {
        id: sess(id),
        ticket: None,
        agent: None,
        root,
        repos: BTreeMap::from(repos),
    };
    s.create_session(&manifest, t(10)).unwrap();
    let (from, to) = (Lifecycle::Creating, Lifecycle::Active);
    assert!(s.set_lifecycle(&sess(id), from, to, None, t(11)).unwrap());
    sess(id)
}

fn remove(s: &Store, id: &SessionId) {
    for (from, to) in [
        (Lifecycle::Active, Lifecycle::Removing),
        (Lifecycle::Removing, Lifecycle::Removed),
    ] {
        assert!(s.set_lifecycle(id, from, to, None, t(12)).unwrap());
    }
}

/// `n` entries of every kind over a few blobs, in path order.
fn mixed(s: &Store, n: usize) -> Vec<OverlayEntry> {
    let blobs = [1u8, 2, 3].map(|b| s.put_bytes(&[b; 64]).unwrap());
    (0..n)
        .map(|i| {
            let blob = blobs[i % blobs.len()].clone();
            let (kind, mode) = match i % 5 {
                0 => (EntryKind::Added { blob }, 0o100644),
                1 => (EntryKind::Modified { blob }, 0o100755),
                2 => (EntryKind::Deleted, 0),
                3 => {
                    let from = rp(&format!("old/{i:04}.rs"));
                    (EntryKind::Renamed { from, blob }, 0o100644)
                }
                _ => (EntryKind::Untracked { blob }, 0o120000),
            };
            let path = rp(&format!("src/{i:04}.rs"));
            OverlayEntry { path, kind, mode }
        })
        .collect()
}

fn tool(id: impl Into<String>) -> CheckpointReason {
    CheckpointReason::ToolCall { id: id.into() }
}

/// A checkpoint of `at`'s repo on the base `at`.
fn cp(session: &str, at: &BaseGen, call: &str, entries: &[OverlayEntry]) -> Checkpoint {
    Checkpoint {
        id: cid(999),
        session: sess(session),
        repo: at.repo.clone(),
        base: at.clone(),
        at: t(50),
        reason: tool(call),
        entries: entries.to_vec(),
    }
}

/// (headers, entry rows, references)
fn counts(env: &Env) -> (i64, i64, i64) {
    let c = ro(&env.db());
    let n = |table: &str| {
        c.query_row(&format!("SELECT count(*) FROM {table}"), (), |r| r.get(0))
            .unwrap()
    };
    (
        n("checkpoints"),
        n("overlay_entries"),
        n("checkpoint_overlay_refs"),
    )
}

/// The checkpoint whose list `id` shares.
fn source(env: &Env, session: &str, id: CheckpointId) -> Option<u64> {
    ro(&env.db())
        .query_row(
            "SELECT source FROM checkpoint_overlay_refs WHERE session = ?1 AND checkpoint = ?2",
            params![session, u64::from(id) as i64],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .unwrap()
        .map(|id| id as u64)
}

fn foreign_keys_hold(env: &Env) -> bool {
    let c = ro(&env.db());
    let first = c.query_row("PRAGMA foreign_key_check", (), |_| Ok(()));
    first.optional().unwrap().is_none()
}

// ------------------------------------------------------------------ tests

#[test]
fn a_hundred_calls_over_a_thousand_unchanged_paths_store_them_once() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let list = mixed(&s, 1000);
    let mut want = Vec::new();
    for i in 1..=100 {
        let mut cp = tool_cp(&format!("call-{i}"), list.clone());
        cp.at = t(100 + i);
        // The order of the entries given is not part of the list.
        if i % 2 == 0 {
            cp.entries.reverse();
        }
        assert_eq!(s.record_checkpoint(cp.clone()).unwrap(), cid(i));
        want.push(Checkpoint {
            id: cid(i),
            entries: list.clone(),
            ..cp
        });
    }
    assert_eq!(counts(&env), (100, 1000, 99));
    for i in 2..=100 {
        assert_eq!(source(&env, sid().as_str(), cid(i)), Some(1), "one hop");
    }

    // A replayed call is still its first checkpoint, whatever it sends.
    let replay = tool_cp("call-50", vec![deleted("other")]);
    assert_eq!(s.record_checkpoint(replay).unwrap(), cid(50));
    assert_eq!(counts(&env), (100, 1000, 99));

    // Header, time, reason and list of each, for every kind of reader.
    let reads_all = |s: &Store| {
        for cp in &want {
            assert_eq!(&s.checkpoint(&sid(), cp.id).unwrap(), cp);
        }
        let latest = s.latest_checkpoint(&sid(), &repo()).unwrap();
        assert_eq!(latest.as_ref(), want.last());
        let infos = s.checkpoints(&sid(), None).unwrap();
        assert!(infos.iter().all(|i| i.entries == 1000));
        s.quick_check().unwrap();
    };
    reads_all(&s);
    reads_all(&Store::open_read_only(&env.root).unwrap());
    s.close().unwrap();
    reads_all(&env.open());
}

#[test]
fn a_list_with_one_change_is_stored_in_full_and_shared_from_there() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let list = mixed(&s, 50);
    let other = s.put_bytes(b"another content").unwrap();
    type Edit = fn(&mut OverlayEntry, BlobId);
    let changes: [(&str, usize, Edit); 5] = [
        ("path", 0, |e, _| e.path = rp("src/9999.rs")),
        ("kind", 0, |e, _| {
            let EntryKind::Added { blob } = e.kind.clone() else {
                panic!("{e:?}")
            };
            e.kind = EntryKind::Modified { blob };
        }),
        ("blob", 0, |e, other| {
            e.kind = EntryKind::Added { blob: other }
        }),
        ("from_path", 3, |e, _| {
            let EntryKind::Renamed { from, .. } = &mut e.kind else {
                panic!("{e:?}")
            };
            *from = rp("old/9999.rs");
        }),
        ("mode", 0, |e, _| e.mode = 0o100755),
    ];
    let record = |call: String, entries: &[OverlayEntry]| {
        let id = s.record_checkpoint(tool_cp(&call, entries.to_vec()));
        let id = id.unwrap();
        let mut want = entries.to_vec();
        want.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(s.checkpoint(&sid(), id).unwrap().entries, want, "{call}");
        (id, source(&env, sid().as_str(), id))
    };
    for (what, at, change) in changes {
        let mut changed = list.clone();
        change(&mut changed[at], other.clone());
        let rows = counts(&env).1;
        assert_eq!(record(format!("{what}-before"), &list).1, None, "{what}");
        let (id, shares) = record(format!("{what}-changed"), &changed);
        assert_eq!(shares, None, "{what}");
        assert_eq!(counts(&env).1, rows + 100, "{what}");
        let (_, shares) = record(format!("{what}-again"), &changed);
        assert_eq!(shares, Some(u64::from(id)), "{what}");
        assert_eq!(counts(&env).1, rows + 100, "{what}");
    }
    // One entry more, and one less.
    let shorter = record("shorter".into(), &list[1..]);
    let longer = record("longer".into(), &list);
    assert_eq!((shorter.1, longer.1), (None, None));
}

#[test]
fn a_list_is_shared_only_within_a_session_repo_and_base() {
    let (env, s) = setup();
    let list = mixed(&s, 20);
    let (app1, app2, lib1) = (base("app", '1'), base("app", '2'), base("lib", '1'));
    let shares = |session: &str, at: &BaseGen, call: &str| {
        let id = s.record_checkpoint(cp(session, at, call, &list)).unwrap();
        (u64::from(id), source(&env, session, id))
    };
    assert_eq!(shares("s-aaaaaaaa", &app1, "1"), (1, None));
    assert_eq!(shares("s-aaaaaaaa", &lib1, "1"), (2, None), "another repo");
    assert_eq!(
        shares("s-bbbbbbbb", &app1, "1"),
        (1, None),
        "another session"
    );
    assert_eq!(shares("s-aaaaaaaa", &app1, "2"), (3, Some(1)));
    assert_eq!(shares("s-aaaaaaaa", &lib1, "2"), (4, Some(2)));
    assert_eq!(shares("s-bbbbbbbb", &app1, "2"), (2, Some(1)));
    assert_eq!(shares("s-aaaaaaaa", &app2, "3"), (5, None), "another base");
    assert_eq!(shares("s-aaaaaaaa", &app2, "4"), (6, Some(5)));
    // Only the newest checkpoint of the workspace is compared.
    assert_eq!(shares("s-aaaaaaaa", &app1, "5"), (7, None));

    // An empty list has nothing to share.
    let before = counts(&env);
    for call in ["e1", "e2"] {
        let id = s
            .record_checkpoint(cp("s-bbbbbbbb", &lib1, call, &[]))
            .unwrap();
        assert!(
            s.checkpoint(&sess("s-bbbbbbbb"), id)
                .unwrap()
                .entries
                .is_empty()
        );
    }
    assert_eq!(counts(&env), (before.0 + 2, before.1, before.2));
    s.quick_check().unwrap();
}

/// Any mix of lists, repos, bases and sessions reads back as recorded.
#[test]
fn whatever_is_shared_reads_back_as_recorded() {
    let (env, s) = setup();
    let list = mixed(&s, 12);
    let mut changed = list.clone();
    changed[1].mode = 0o100644;
    let lists = [list.clone(), changed, list[..11].to_vec(), Vec::new()];
    let mut seed = 20_261_221u64;
    let mut pick = |n: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as usize % n
    };
    let mut want = Vec::new();
    // What the last checkpoint of each workspace was, for the rule itself:
    // the same base and the same list, which is not empty.
    let mut last = BTreeMap::new();
    let (mut shared, mut stored) = (0, 0);
    for i in 0..150 {
        let session = ["s-aaaaaaaa", "s-bbbbbbbb"][pick(2)];
        // Mostly the same place and list, as in a real session.
        let (repo, tree) = (
            ["app", "app", "app", "lib"][pick(4)],
            ['1', '1', '1', '2'][pick(4)],
        );
        let list = [0, 0, 0, 0, 1, 2, 3][pick(7)];
        let entries = &lists[list];
        let before = last.insert((session, repo), (tree, list));
        if before == Some((tree, list)) && !entries.is_empty() {
            shared += 1;
        } else {
            stored += entries.len();
        }
        let cp = cp(session, &base(repo, tree), &format!("call-{i}"), entries);
        let id = s.record_checkpoint(cp.clone()).unwrap();
        want.push(Checkpoint { id, ..cp });
    }
    for cp in &want {
        assert_eq!(&s.checkpoint(&cp.session, cp.id).unwrap(), cp);
    }
    s.quick_check().unwrap();
    assert!(shared > 0, "the mix does share");
    assert_eq!(counts(&env), (150, stored as i64, shared));
}

#[test]
fn the_schema_refuses_what_is_not_one_step_to_an_equal_header() {
    let (env, s) = setup();
    let list = mixed(&s, 3);
    let (app1, app2, lib1) = (base("app", '1'), base("app", '2'), base("lib", '1'));
    let record = |at: &BaseGen, call: &str, entries: &[OverlayEntry]| {
        s.record_checkpoint(cp("s-aaaaaaaa", at, call, entries))
            .unwrap();
    };
    record(&app1, "1", &list); // 1: has the list
    record(&app1, "2", &list); // 2: shares it
    record(&lib1, "3", &list); // 3: another repo
    record(&app1, "4", &list[..2]); // 4: another count
    record(&app2, "5", &list); // 5: another base
    record(&app1, "6", &[]); // 6 and 7: no entries
    record(&app1, "7", &[]);
    assert_eq!(counts(&env), (7, 11, 1));

    let (c, _gate) = raw(&env.db(), false);
    // Headers without a list: 10 and 11 on app/1, 12 in the other session.
    let header = "INSERT INTO checkpoints (session, id, repo, base_gen, at_ns, reason, entries) \
                  SELECT ?1, ?2, repo, base_gen, at_ns, 'before_publish', entries FROM checkpoints \
                  WHERE session = 's-aaaaaaaa' AND id = 1";
    for (session, id) in [("s-aaaaaaaa", 10), ("s-aaaaaaaa", 11), ("s-bbbbbbbb", 12)] {
        c.execute(header, params![session, id]).unwrap();
    }
    let refer = |session: &str, checkpoint: i64, source: i64| {
        c.execute(
            "INSERT INTO checkpoint_overlay_refs (session, checkpoint, source) VALUES (?1, ?2, ?3)",
            params![session, checkpoint, source],
        )
        .map_err(|e| e.to_string())
    };
    for (why, checkpoint, source) in [
        ("itself", 10, 10),
        ("a later one", 1, 10),
        ("another reference", 10, 2),
        ("another repo", 10, 3),
        ("another count", 10, 4),
        ("another base", 10, 5),
        ("nothing to share", 7, 6),
        ("a missing one", 10, 9),
        ("from a missing one", 99, 1),
        ("one that has rows", 5, 1),
        ("a second source", 2, 1),
    ] {
        let refused = refer("s-aaaaaaaa", checkpoint, source);
        assert!(refused.is_err(), "{why}: {checkpoint} -> {source}");
    }
    assert!(refer("s-bbbbbbbb", 12, 1).is_err(), "another session");
    refer("s-aaaaaaaa", 11, 10).unwrap();
    let e = refer("s-aaaaaaaa", 10, 1).unwrap_err();
    assert!(
        e.contains("illegal insert"),
        "10 has a reference to it: {e}"
    );

    let e = c.execute("UPDATE checkpoint_overlay_refs SET source = 1", ());
    assert!(e.unwrap_err().to_string().contains("immutable"));
    let e = c.execute("DELETE FROM checkpoint_overlay_refs", ());
    assert!(e.unwrap_err().to_string().contains("outside gc"));
    drop((c, _gate));
    // Even gc cannot take a list away from under its references: not its
    // rows, and not its header.
    let (c, _gate) = raw(&env.db(), true);
    let rows = "DELETE FROM overlay_entries WHERE checkpoint = 1";
    let e = c.execute(rows, ()).unwrap_err().to_string();
    assert!(e.contains("shared list"), "{e}");
    c.execute("DELETE FROM overlay_entries WHERE checkpoint = 4", ())
        .unwrap();
    let e = c.execute("DELETE FROM checkpoints WHERE id = 1", ());
    assert!(e.is_err(), "the header has a reference to it");
    c.execute("DELETE FROM checkpoint_overlay_refs", ())
        .unwrap();
    assert_eq!(c.execute(rows, ()).unwrap(), 3);
}

/// Child: gc with small batches, stopped after batch `STOP_AFTER`.
#[test]
fn stopped_gc_child() {
    if !is_child() {
        return;
    }
    let s = Store::open(&env_path("STRATA_ROOT"), &[&env_path("STRATA_CHECKOUT")]).unwrap();
    let n = std::env::var("STOP_AFTER").unwrap().parse().unwrap();
    s.arm(Seam::GcBatchRows { rows: 2 });
    s.arm(Seam::GcPauseAfterBatch { n });
    thread::scope(|sc| {
        sc.spawn(|| s.gc(GC_ALL));
        s.wait_paused();
        // Half collected is not damaged.
        s.quick_check().unwrap();
        say("PAUSED");
        wait_go(); // never comes: the parent sends SIGKILL
    });
}

/// A shared list goes with the last checkpoint that reads it, so a gc that
/// dies in between leaves a sound store the next one finishes.
#[test]
fn a_killed_gc_leaves_no_reference_without_its_list() {
    // 2, then 3, then 1, which has the list, with 4 and the session.
    for (stop_after, left) in [(1, (3, 5, 2)), (2, (2, 5, 1)), (3, (0, 0, 0))] {
        let (env, s) = setup();
        let list = mixed(&s, 5);
        for call in ["1", "2", "3", "4"] {
            let cp = cp("s-aaaaaaaa", &base("app", '1'), call, &list);
            s.record_checkpoint(cp).unwrap();
        }
        assert_eq!(counts(&env), (4, 5, 3));
        remove(&s, &sess("s-aaaaaaaa"));
        s.close().unwrap();

        let n = stop_after.to_string();
        let mut envs = child_env(&env);
        envs.push(("STOP_AFTER", n));
        let envs: Vec<_> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut child = spawn_child("stopped_gc_child", &envs);
        child.wait_for("PAUSED");
        child.sigkill();

        assert_eq!(counts(&env), left, "after {stop_after}");
        let s = env.open();
        s.quick_check().unwrap();
        for c in s.checkpoints(&sess("s-aaaaaaaa"), None).unwrap() {
            let whole = s.checkpoint(&sess("s-aaaaaaaa"), c.id).unwrap();
            assert_eq!(whole.entries, list, "after {stop_after}");
        }
        assert!(foreign_keys_hold(&env));
        s.gc(GC_ALL).unwrap();
        assert_eq!(counts(&env), (0, 0, 0), "after {stop_after}");
        assert!(s.session(&sess("s-aaaaaaaa")).unwrap().is_none());
    }
}

/// While only `app` changes, all checkpoints of `lib` share one list, up to
/// the last one of the session. The session is deleted in small steps all the
/// same, and what is left after each can be read.
#[test]
fn a_list_shared_to_the_end_does_not_hold_up_the_rest() {
    let (env, s) = setup();
    let id = sess("s-aaaaaaaa");
    let list = mixed(&s, 6);
    for n in 1..=5 {
        for (repo, entries) in [("app", &list[..n]), ("lib", &list[..])] {
            let cp = cp(id.as_str(), &base(repo, '1'), &n.to_string(), entries);
            s.record_checkpoint(cp).unwrap();
        }
    }
    // Checkpoint 2 has the list of 4, 6, 8 and 10.
    assert_eq!(counts(&env), (10, 1 + 2 + 3 + 4 + 5 + 6, 4));
    remove(&s, &id);

    s.arm(Seam::GcBatchRows { rows: 4 });
    (1..=4).for_each(|n| s.arm(Seam::GcPauseAfterBatch { n }));
    let mut seen = Vec::new();
    thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc(GC_ALL));
        for _ in 1..=4 {
            s.wait_paused();
            let left = s.checkpoints(&id, None).unwrap_or_default();
            let whole = |c: &CheckpointInfo| {
                let cp = s.checkpoint(&id, c.id);
                cp.is_ok_and(|cp| cp.entries.len() as u64 == c.entries)
            };
            let sound = left.iter().all(whole) && s.quick_check().is_ok();
            let history = s.history_page(&id, &HistoryFilter::default(), None, 9);
            let left: Vec<u64> = left.iter().map(|c| c.id.into()).collect();
            seen.push((left, sound, history.map(|_| ())));
            s.release();
        }
        assert_eq!(gc.join().unwrap().unwrap().checkpoints, 10);
    });
    let steps: [&[u64]; 4] = [
        &[2, 4, 5, 6, 7, 8, 9, 10],
        &[2, 6, 7, 8, 9, 10],
        &[2, 8, 9, 10],
        &[2, 10],
    ];
    assert_eq!(seen.len(), steps.len());
    for ((left, sound, history), expected) in seen.into_iter().zip(steps) {
        assert_eq!((left.as_slice(), sound), (expected, true));
        assert_reason(
            &history.unwrap_err(),
            Code::NoSuchSession,
            "history_deleted",
        );
    }
    assert_eq!(counts(&env), (0, 0, 0));
}

/// Checkpoints that share a list have few rows, but each header takes the
/// engine a look through all entries of the store. A step has 100 at most.
#[test]
fn a_step_of_gc_has_a_hundred_checkpoints_at_most() {
    let (env, s) = setup();
    let list = mixed(&s, 2);
    for n in 1..=250 {
        let cp = cp("s-aaaaaaaa", &base("app", '1'), &n.to_string(), &list);
        s.record_checkpoint(cp).unwrap();
    }
    assert_eq!(counts(&env), (250, 2, 249));
    remove(&s, &sess("s-aaaaaaaa"));
    (1..=2).for_each(|n| s.arm(Seam::GcPauseAfterBatch { n }));
    let mut left = Vec::new();
    thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc(GC_ALL).unwrap());
        for _ in 1..=2 {
            s.wait_paused();
            left.push(counts(&env));
            s.release();
        }
        assert_eq!(gc.join().unwrap().checkpoints, 250);
    });
    assert_eq!(left, [(150, 2, 149), (50, 2, 49)]);
    assert_eq!(counts(&env), (0, 0, 0));
}

/// Child: a checkpoint that shares its list, stopped before COMMIT.
#[test]
fn unfinished_checkpoint_child() {
    if !is_child() {
        return;
    }
    let s = Store::open(&env_path("STRATA_ROOT"), &[&env_path("STRATA_CHECKOUT")]).unwrap();
    let list = s.checkpoint(&sid(), cid(1)).unwrap().entries;
    s.arm(Seam::PauseBeforeCommit);
    thread::scope(|sc| {
        sc.spawn(|| s.record_checkpoint(tool_cp("second", list)));
        s.wait_paused();
        say("PAUSED");
        wait_go(); // never comes: the parent sends SIGKILL
    });
}

#[test]
fn a_checkpoint_that_shares_is_written_whole_or_not_at_all() {
    let env = env();
    let s = env.open();
    world(&env, &s);
    let list = mixed(&s, 10);
    s.record_checkpoint(tool_cp("first", list.clone())).unwrap();
    assert_eq!(counts(&env), (1, 10, 0));

    s.arm(Seam::AfterCheckpointRow);
    let e = s.record_checkpoint(tool_cp("second", list.clone()));
    assert!(e.is_err());
    assert_eq!(counts(&env), (1, 10, 0), "no header without its reference");
    s.close().unwrap();

    let envs = child_env(&env);
    let envs: Vec<_> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut child = spawn_child("unfinished_checkpoint_child", &envs);
    child.wait_for("PAUSED");
    child.sigkill();

    let s = env.open();
    assert_eq!(counts(&env), (1, 10, 0));
    // The retry of the same call is recorded now, and shares.
    let id = s
        .record_checkpoint(tool_cp("second", list.clone()))
        .unwrap();
    assert_eq!(id, cid(2));
    assert_eq!(counts(&env), (2, 10, 1));
    assert_eq!(s.checkpoint(&sid(), id).unwrap().entries, list);
    s.quick_check().unwrap();
}

/// Sets the flag as it goes, also in a panic: the thread that waits for the
/// flag would never end, nor would the scope it runs in.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn gc_beside_new_checkpoints_keeps_what_they_share() {
    let (env, s) = setup();
    s.arm(Seam::AgeFloor { secs: 0 });
    let list = mixed(&s, 40);
    let app = base("app", '1');
    let kept = |i: u64| cp("s-aaaaaaaa", &app, &format!("call-{i}"), &list);
    s.record_checkpoint(kept(1)).unwrap();
    let last = 12;
    let done = AtomicBool::new(false);
    thread::scope(|sc| {
        let gc = sc.spawn(|| {
            let mut removed = 0;
            while !done.load(Ordering::SeqCst) {
                removed += s.gc(GC_ALL).unwrap().sessions;
            }
            removed
        });
        let stop = Stop(&done);
        for i in 2..=last {
            // A session with lists of its own over the same blobs goes away.
            let letter = char::from(b'a' + i as u8);
            let old = session(&env, &s, &format!("s-oldaaaa{letter}"));
            for call in ["1", "2"] {
                s.record_checkpoint(cp(old.as_str(), &app, call, &list))
                    .unwrap();
            }
            remove(&s, &old);
            assert_eq!(s.record_checkpoint(kept(i)).unwrap(), cid(i));
        }
        drop(stop);
        assert!(gc.join().unwrap() > 0, "gc ran beside the checkpoints");
    });
    s.gc(GC_ALL).unwrap();
    assert_eq!(counts(&env), (last as i64, 40, last as i64 - 1));
    for i in 1..=last {
        let got = s.checkpoint(&sess("s-aaaaaaaa"), cid(i)).unwrap();
        assert_eq!(got.entries, list);
    }
    for e in &list {
        if let EntryKind::Added { blob } | EntryKind::Modified { blob } = &e.kind {
            s.verify_blob(blob).unwrap();
        }
    }
    s.quick_check().unwrap();
}

/// A reference that leads nowhere sound is reported, never followed.
#[test]
fn a_damaged_reference_is_corrupt_not_an_empty_list() {
    let damaged = |sql: &str| {
        let env = env();
        let s = env.open();
        world(&env, &s);
        let list = mixed(&s, 5);
        for call in ["1", "2"] {
            s.record_checkpoint(tool_cp(call, list.clone())).unwrap();
        }
        s.quick_check().unwrap();
        // Like a damaged file: without foreign keys, and the trigger that
        // keeps shared rows steps aside.
        let gate = raw(&env.db(), true);
        let c = bare(&env.db());
        let guard = "SELECT sql FROM sqlite_schema WHERE name = 'overlay_entries_shared_no_delete'";
        let guard: String = c.query_row(guard, (), |r| r.get(0)).unwrap();
        c.execute_batch(&format!(
            "DROP TRIGGER overlay_entries_shared_no_delete; {sql}; {guard};"
        ))
        .unwrap();
        drop((c, gate));
        (env, s, list)
    };
    let reads = |s: &Store, reason: &str| {
        for e in [
            s.checkpoint(&sid(), cid(2)).unwrap_err(),
            s.latest_checkpoint(&sid(), &repo()).unwrap_err(),
            s.quick_check().unwrap_err(),
        ] {
            assert_reason(&e, Code::Corrupt, reason);
        }
    };

    // It has rows of its own as well.
    let (env, s, list) = damaged(
        "INSERT INTO overlay_entries (session, checkpoint, path, kind, mode) \
         VALUES ('s-crashtst', 2, 'x', 'deleted', 0)",
    );
    reads(&s, "overlay_ref");
    assert_eq!(s.checkpoint(&sid(), cid(1)).unwrap().entries.len(), 5);
    // Nor is it compared with: the next checkpoint reports it and writes
    // nothing.
    let e = s.record_checkpoint(tool_cp("3", list)).unwrap_err();
    assert_reason(&e, Code::Corrupt, "overlay_ref");
    assert_eq!(counts(&env), (2, 6, 1));

    // The header it names is gone.
    let (_env, s, _) = damaged("DELETE FROM checkpoints WHERE id = 1");
    reads(&s, "overlay_ref");

    // The list it names lost a row.
    let (env, s, list) = damaged("DELETE FROM overlay_entries WHERE path = 'src/0002.rs'");
    reads(&s, "entries_mismatch");
    // The next checkpoint does not build on it.
    let id = s.record_checkpoint(tool_cp("3", list.clone())).unwrap();
    assert_eq!(source(&env, sid().as_str(), id), None);
    assert_eq!(s.checkpoint(&sid(), id).unwrap().entries, list);
}
