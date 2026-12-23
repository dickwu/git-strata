//! store.md "Schema v10": what the store knows of a merge, from the commit
//! that opens it to the gc that forgets it.
mod support;

use std::collections::BTreeMap;
use std::thread;
use std::time::SystemTime;

use strata_store::*;
use strata_types::{CheckpointId, Code, SessionId};
use support::fork::{copy_state, fork, parent};
use support::snap::*;
use support::world::{orphans, t};
use support::*;

/// The parent `s-aaaaaaaa`, its fork `s-bbbbbbbb`, new work in both, and
/// `snap-cccccccc` of the parent with that work.
struct Pair {
    parent: SessionRecord,
    fork: SessionId,
    /// What the fork did in `app` since it was made.
    step: MergeStep,
}

fn pair(env: &Env, s: &Store) -> Pair {
    let seen = parent(env, s);
    let made = fork(env, s, "bbbbbbbb");
    let ours = checkpoint(s, &seen, b"ours");
    ready(s, "cccccccc", &seen, ours);
    let step = MergeStep {
        fork_from: made.repos[&name("app")].checkpoint.unwrap(),
        fork_to: copy_state(s, "bbbbbbbb"),
        ours,
        changed: true,
    };
    Pair {
        parent: seen,
        fork: made.session,
        step,
    }
}

impl Pair {
    fn id(&self) -> &SessionId {
        &self.parent.manifest.id
    }

    fn begin(&self, s: &Store, step: MergeStep) -> Result<MergeRecord> {
        let steps = BTreeMap::from([(name("app"), step)]);
        s.begin_merge(self.id(), &self.fork, &snap("cccccccc"), &steps, t(120))
    }

    /// Open the move that puts `merge` in place.
    fn open_move(&self, s: &Store, merge: &MergeRecord) -> u64 {
        let ws = &self.parent.manifest.repos[&name("app")];
        let staging = self.parent.manifest.root.join("stage");
        let n = s
            .begin_move(self.id(), &name("app"), &ws.base, &ws.head, &staging, t(20))
            .unwrap();
        s.set_merge_move(merge.id, &name("app"), n).unwrap();
        n
    }

    fn set(&self, s: &Store, n: u64, to: MoveState) {
        let conflicts = (to == MoveState::Swapping).then_some(&[][..]);
        let from = MoveState::Preparing;
        assert!(
            s.set_move_state(self.id(), &name("app"), n, from, to, conflicts, t(21))
                .unwrap()
        );
    }

    /// A merge from the first to the last commit.
    fn merge(&self, s: &Store, step: MergeStep) -> MergeRecord {
        let merge = self.begin(s, step).unwrap();
        if step.changed {
            let n = self.open_move(s, &merge);
            self.set(s, n, MoveState::Swapping);
            s.finish_move(self.id(), &name("app"), n, &[], t(22))
                .unwrap();
        }
        s.end_merge(merge.id, t(121)).unwrap()
    }

    fn last(&self, s: &Store) -> MergeRecord {
        s.merges_into(self.id()).unwrap().pop().unwrap()
    }
}

#[test]
fn a_repo_is_merged_once_its_move_is_done() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);

    let merge = p.begin(&s, p.step).unwrap();
    let row = MergeRepo {
        step: p.step,
        generation: None,
        merged: false,
        reverts: Vec::new(),
    };
    let running = MergeRecord {
        id: 1,
        parent: p.id().clone(),
        fork: p.fork.clone(),
        snapshot: snap("cccccccc"),
        state: MergeProgress::Running,
        started: t(120),
        ended: None,
        repos: BTreeMap::from([(name("app"), row.clone())]),
    };
    assert_eq!(merge, running);

    let n = p.open_move(&s, &merge);
    p.set(&s, n, MoveState::Swapping);
    assert_eq!(
        p.last(&s).repos[&name("app")],
        MergeRepo {
            generation: Some(n),
            ..row
        }
    );
    s.finish_move(p.id(), &name("app"), n, &[], t(22)).unwrap();
    assert!(p.last(&s).repos[&name("app")].merged);

    let done = s.end_merge(merge.id, t(121)).unwrap();
    assert_eq!(
        (done.state, done.ended),
        (MergeProgress::Done, Some(t(121)))
    );
    assert_eq!(s.merges_into(p.id()).unwrap(), [done]);
    assert!(s.merges_into(&p.fork).unwrap().is_empty());
}

#[test]
fn a_merge_that_changes_nothing_is_done_without_a_move() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let same = MergeStep {
        changed: false,
        ..p.step
    };
    let merge = p.begin(&s, same).unwrap();
    assert!(merge.repos[&name("app")].merged);
    let done = s.end_merge(merge.id, t(121)).unwrap();
    assert_eq!(done.state, MergeProgress::Done);
}

/// A restore of the repo to a checkpoint from before a merge takes the merge
/// out of the workspace, and one to a checkpoint that has it returns it.
#[test]
fn a_restore_decides_which_merges_are_in_effect() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let (app, record) = (name("app"), |bytes: &[u8]| checkpoint(&s, &p.parent, bytes));
    let first = p.merge(&s, p.step);
    assert!(first.repos[&app].in_effect());
    let merged = record(b"merged");
    // The second merge finds nothing new, and does not change the workspace.
    let now = s.session(p.id()).unwrap().unwrap();
    ready(&s, "dddddddd", &now, merged);
    let same = MergeStep {
        ours: merged,
        changed: false,
        ..p.step
    };
    let steps = BTreeMap::from([(app.clone(), same)]);
    let second = s
        .begin_merge(p.id(), &p.fork, &snap("dddddddd"), &steps, t(130))
        .unwrap();
    s.end_merge(second.id, t(131)).unwrap();

    let in_effect = || -> Vec<bool> {
        let all = s.merges_into(p.id()).unwrap();
        all.iter().map(|m| m.repos[&app].in_effect()).collect()
    };
    // Both return the checkpoint that was made before the restore.
    let stops_halfway = |target: CheckpointId| {
        let before = record(b"before");
        s.note_restore_start(p.id(), &app, target, before).unwrap();
        before
    };
    let restore = |target: CheckpointId| {
        let before = stops_halfway(target);
        s.note_restore_end(p.id(), &app, target, before).unwrap();
        before
    };
    assert_eq!(in_effect(), [true, true]);
    let had_both = restore(p.step.ours);
    assert_eq!(in_effect(), [false, false]);
    let had_none = record(b"without them");
    restore(p.step.ours);
    assert_eq!(in_effect(), [false, false], "it was gone already");

    stops_halfway(merged);
    assert_eq!(in_effect(), [false, false], "not all of it is back");
    restore(merged);
    assert_eq!(in_effect(), [true, false], "from between the two");
    restore(had_both);
    assert_eq!(in_effect(), [true, true]);
    stops_halfway(had_none);
    assert_eq!(in_effect(), [false, false], "newer than both, without them");
    let last = p.last(&s).repos[&app].clone();
    assert_eq!(last.reverts.len(), 3);
    assert!(last.merged, "that it was made stays");

    // Another repo, and a session nothing was merged into, are not touched.
    s.note_restore_end(p.id(), &name("lib"), merged, had_none)
        .unwrap();
    s.note_restore_end(&p.fork, &app, merged, had_none).unwrap();
    assert_eq!(p.last(&s).repos[&app], last);
}

#[test]
fn a_merge_whose_move_ended_otherwise_is_stopped() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let merge = p.begin(&s, p.step).unwrap();
    let n = p.open_move(&s, &merge);
    p.set(&s, n, MoveState::Refused);
    let stopped = s.end_merge(merge.id, t(121)).unwrap();
    assert_eq!(stopped.state, MergeProgress::Stopped);
    assert!(!stopped.repos[&name("app")].merged);

    let again = p.begin(&s, p.step).unwrap();
    assert_eq!((again.id, again.state), (2, MergeProgress::Running));
    assert_eq!(p.last(&s), again);
}

/// A swap whose end nobody saw may be in place all the same. Whoever settles
/// it settles whether the repo is merged.
#[test]
fn a_repo_whose_move_is_accepted_later_counts_as_merged() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let merge = p.begin(&s, p.step).unwrap();
    let n = p.open_move(&s, &merge);
    p.set(&s, n, MoveState::Swapping);
    let scene = serde_json::json!({ "why": "test" });
    s.fail_move(p.id(), &name("app"), n, &scene, t(22)).unwrap();
    let stopped = s.end_merge(merge.id, t(121)).unwrap();
    assert_eq!(stopped.state, MergeProgress::Stopped);
    assert!(!stopped.repos[&name("app")].merged);

    s.resolve_move(p.id(), &name("app"), n, true, t(23))
        .unwrap();
    let after = p.last(&s);
    assert!(after.repos[&name("app")].merged);
    assert_eq!(after.state, MergeProgress::Stopped, "how it ended stays");
}

#[test]
fn a_merge_nobody_ended_is_ended_by_the_next_one_or_the_next_start() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let first = p.begin(&s, p.step).unwrap();
    let second = p.begin(&s, p.step).unwrap();
    let states = || -> Vec<(u64, MergeProgress)> {
        let all = s.merges_into(p.id()).unwrap();
        all.into_iter().map(|m| (m.id, m.state)).collect()
    };
    let (stopped, running) = (MergeProgress::Stopped, MergeProgress::Running);
    assert_eq!(states(), [(first.id, stopped), (second.id, running)]);

    let ended = s.end_cut_off_merges(t(130)).unwrap();
    assert_eq!(ended, [p.last(&s)]);
    assert_eq!((ended[0].id, ended[0].state), (second.id, stopped));
    assert_eq!(ended[0].ended, Some(t(130)));
    assert!(s.end_cut_off_merges(t(131)).unwrap().is_empty());
}

#[test]
fn a_merge_outlives_the_fork_and_goes_with_the_parent() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let merge = p.begin(&s, p.step).unwrap();
    let n = p.open_move(&s, &merge);
    p.set(&s, n, MoveState::Refused);
    let ended = s.end_merge(merge.id, t(121)).unwrap();
    s.arm(Seam::AgeFloor { secs: 0 });
    let collect = |id: &SessionId| {
        remove(&s, id);
        let report = s.gc(K0).unwrap();
        assert!(report.error.is_none(), "{report:?}");
        assert_eq!(report.sessions, 1, "{report:?}");
        assert!(s.session(id).unwrap().is_none());
        assert_eq!(orphans(&env), [""; 0]);
    };

    collect(&p.fork);
    assert_eq!(s.merges_into(p.id()).unwrap(), [ended]);
    for id in ["aaaaaaaa", "cccccccc"] {
        release(&s, id, ReleaseReason::Dropped, 300);
    }
    collect(p.id());
    assert!(s.merges_into(p.id()).unwrap().is_empty());
}

/// gc deletes a session in several transactions, and the engine checks no
/// reference in them (`Store::write_deleting_no_fk`). What a fork, a merge and
/// a snapshot say about the session goes with the first one, so after each of
/// them every row that is left has its parent.
#[test]
fn no_step_of_gc_leaves_a_row_without_its_parent() {
    /// Two for each of the two sessions.
    const STEPS: u64 = 4;
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    // The two checkpoints it has share one list, and go together.
    let fork = s.session(&p.fork).unwrap().unwrap();
    checkpoint(&s, &fork, b"more");
    p.merge(&s, p.step);
    for id in ["aaaaaaaa", "cccccccc"] {
        release(&s, id, ReleaseReason::Dropped, 300);
    }
    for id in [p.id(), &p.fork] {
        remove(&s, id);
    }
    let rows = |table: &str| -> i64 {
        let q = format!("SELECT count(*) FROM {table}");
        bare(&env.db()).query_row(&q, [], |r| r.get(0)).unwrap()
    };
    let hot = [
        "merge_repos",
        "merges",
        "fork_repos",
        "forks",
        "snapshot_repos",
        "snapshots",
    ];
    for table in hot {
        assert!(rows(table) > 0, "{table} has a row to lose");
    }

    s.arm(Seam::AgeFloor { secs: 0 });
    // One list of files makes a transaction.
    s.arm(Seam::GcBatchRows { rows: 1 });
    for n in 1..=STEPS {
        s.arm(Seam::GcPauseAfterBatch { n });
    }
    // The sessions are old enough and their snapshots are not: these go with
    // the session, and not before it.
    let keep = SystemTime::now().duration_since(t(200)).unwrap();
    // A failed assertion would leave gc in its pause.
    let steps: Vec<_> = thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc(keep));
        let steps = (0..STEPS).map(|_| {
            s.wait_paused();
            let left = (rows("sessions"), rows("checkpoints"), orphans(&env));
            s.release();
            left
        });
        let steps = steps.collect();
        let report = gc.join().unwrap().unwrap();
        assert!(report.error.is_none(), "{report:?}");
        assert_eq!((report.sessions, report.checkpoints), (2, 5), "{report:?}");
        assert_eq!(report.snapshots, 2, "{report:?}");
        steps
    });
    let whole = |sessions, checkpoints| (sessions, checkpoints, Vec::new());
    assert_eq!(steps, [whole(2, 4), whole(1, 3), whole(1, 1), whole(0, 0)]);
    for table in hot {
        assert_eq!(rows(table), 0, "{table}");
    }
}

#[test]
fn the_archiver_takes_a_session_that_was_merged_into() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let merge = p.begin(&s, p.step).unwrap();
    s.end_merge(merge.id, t(121)).unwrap();
    for id in ["aaaaaaaa", "cccccccc"] {
        release(&s, id, ReleaseReason::Dropped, 300);
    }
    remove(&s, p.id());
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
    assert!(s.session(p.id()).unwrap().is_none());
    assert!(s.merges_into(p.id()).unwrap().is_empty());
}

#[test]
fn only_a_fork_of_the_parent_can_be_merged_into_it() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let other = session(&env, &s, "dddddddd").manifest.id;
    let steps = BTreeMap::from([(name("app"), p.step)]);
    let begin =
        |into: &SessionId, from: &SessionId, held| s.begin_merge(into, from, &held, &steps, t(120));
    begin(p.id(), &other, snap("cccccccc")).expect_err("no fork");
    begin(&other, &p.fork, snap("cccccccc")).expect_err("not its parent");
    begin(p.id(), &p.fork, snap("zzzzzzzz")).expect_err("no snapshot");
    // the parent's first snapshot has another checkpoint of `app`
    begin(p.id(), &p.fork, snap("aaaaaaaa")).expect_err("not what it holds");
    release(&s, "cccccccc", ReleaseReason::Dropped, 300);
    begin(p.id(), &p.fork, snap("cccccccc")).expect_err("released");
    assert!(s.merges_into(p.id()).unwrap().is_empty());

    for e in [
        s.end_merge(7, t(121)).unwrap_err(),
        s.set_merge_move(7, &name("app"), 1).unwrap_err(),
    ] {
        assert_reason(&e, Code::InvalidInput, "no_such_merge");
    }
}

/// The store refuses what no caller of the API can ask for: another verdict,
/// a done merge with an open repo, a second move.
#[test]
fn triggers_refuse_every_other_change() {
    let env = env();
    let s = env.open();
    let p = pair(&env, &s);
    let ended = p.begin(&s, p.step).unwrap();
    s.end_merge(ended.id, t(121)).unwrap();
    let merge = p.begin(&s, p.step).unwrap();
    let n = p.open_move(&s, &merge);
    assert_eq!((merge.id, n), (2, 2));
    let (c, _) = raw(&env.db(), false);
    for sql in [
        "INSERT INTO merges (parent, fork, snapshot, state, started_ns) VALUES ('s-aaaaaaaa', 's-bbbbbbbb', 'snap-cccccccc', 'running', 1)",
        "INSERT INTO merges (parent, fork, snapshot, state, started_ns, ended_ns) VALUES ('s-aaaaaaaa', 's-bbbbbbbb', 'snap-cccccccc', 'done', 1, 2)",
        "INSERT INTO merge_repos (merge_id, parent, repo, fork_from, fork_to, ours, changed) VALUES (1, 's-aaaaaaaa', 'lib', 1, 1, 2, 0)",
        "UPDATE merges SET fork = 's-dddddddd' WHERE id = 2",
        "UPDATE merges SET state = 'done', ended_ns = 3 WHERE id = 2",
        "UPDATE merges SET state = 'stopped' WHERE id = 2",
        "UPDATE merges SET state = 'done' WHERE id = 1",
        "UPDATE merges SET started_ns = 3 WHERE id = 1",
        "UPDATE merge_repos SET fork_to = fork_to + 1 WHERE merge_id = 2",
        "UPDATE merge_repos SET changed = 0 WHERE merge_id = 2",
        "UPDATE merge_repos SET move_n = 2 WHERE merge_id = 2",
        "UPDATE merge_repos SET move_n = 2 WHERE merge_id = 1",
        // one restore at a time, and none is forgotten
        "UPDATE merge_repos SET reverts = '3' WHERE merge_id = 1",
        "UPDATE merge_repos SET reverts = '[3, 4]' WHERE merge_id = 1",
        "UPDATE merge_repos SET reverts = '[3]', fork_to = 9 WHERE merge_id = 1",
        "UPDATE merge_repos SET reverts = '[3]', move_n = NULL WHERE merge_id = 2",
        "UPDATE merge_repos SET reverts = reverts WHERE merge_id = 1",
        "DELETE FROM merge_repos",
        "DELETE FROM merges",
    ] {
        c.execute(sql, ()).expect_err(sql);
    }
    let note = |reverts: &str| {
        let sql = format!("UPDATE merge_repos SET reverts = '{reverts}' WHERE merge_id = 1");
        c.execute(&sql, ())
    };
    assert_eq!(note("[3]").unwrap(), 1);
    note("[]").expect_err("a forgotten restore");
    drop(c);

    // gc may not take a move or a checkpoint that a merge names before it
    let (c, _) = raw(&env.db(), true);
    for sql in [
        "DELETE FROM move_intents WHERE session = 's-aaaaaaaa'",
        "DELETE FROM merges",
    ] {
        c.execute(sql, ()).expect_err(sql);
    }
}
