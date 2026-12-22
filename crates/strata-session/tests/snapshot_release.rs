//! How a snapshot ends (session.md, "Snapshots"): drop, expiry, a capture or
//! a release cut off by a crash, and what an unfinished operation holds.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use strata_session::{SessionSeam, Sessions, SnapshotAsk, SnapshotRefState};
use strata_store::{PublishPhase, ReleaseReason, SnapshotRecord, SnapshotState};
use strata_types::{Action, Batch, Code, CommitOid, ConfirmToken, ReleaseGroup, SnapshotId};
use support::snap::*;
use support::*;

fn commit_oid(s: &str) -> CommitOid {
    CommitOid::try_from(s.to_owned()).unwrap()
}

fn stop(phase: &str) -> SessionSeam {
    SessionSeam::StopAt {
        phase: phase.into(),
    }
}

fn restart(fx: &mut Fx) {
    fx.close_store();
    fx.reopen_store();
}

/// A publish of the snapshot's `tool` checkpoint that has not finished.
fn publish_of(fx: &Fx, record: &SnapshotRecord) -> u64 {
    let batch = Batch {
        session: record.request.session.clone(),
        repo: fx.rn("tool"),
        checkpoint: repo(record, "tool").checkpoint.unwrap(),
        paths: rps(&["src/index.ts"]),
    };
    let group = ReleaseGroup {
        id: 0,
        batches: vec![batch],
    };
    fx.store()
        .record_publish(&group, SystemTime::now())
        .unwrap()
}

#[test]
fn a_drop_deletes_the_refs_and_can_be_repeated() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let got = take(&s, &ask(&id)).unwrap();
    let held = BTreeMap::from([
        (fx.rn("front"), SnapshotRefState::Held),
        (fx.rn("tool"), SnapshotRefState::Held),
    ]);
    assert_eq!(s.snapshot_refs(&got), held);

    let done = s
        .release_snapshot(&got.request.id, ReleaseReason::Dropped)
        .unwrap();
    assert!(
        !done.already && done.pending.is_empty() && done.moved.is_empty(),
        "{done:?}"
    );
    assert!(
        done.unreferenced.is_empty(),
        "main still has the commit: {done:?}"
    );
    assert_eq!(
        (done.record.state, done.record.reason),
        (SnapshotState::Released, Some(ReleaseReason::Dropped))
    );
    assert!(done.record.released.is_some());
    assert_eq!(
        done.record.manifest, got.manifest,
        "the record still says what it was"
    );
    assert_nothing_left(&fx);

    let again = s
        .release_snapshot(&got.request.id, ReleaseReason::Expired)
        .unwrap();
    assert!(again.already);
    assert_eq!(again.record, done.record, "the first release stands");

    let never = SnapshotId::try_from("snap-aaaaaaaa".to_owned()).unwrap();
    let e = s
        .release_snapshot(&never, ReleaseReason::Dropped)
        .unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, Some("no_such_snapshot")),
        "{e:?}"
    );
}

#[test]
fn a_capture_cut_off_anywhere_is_given_up_at_the_next_start() {
    let mut fx = Fx::new();
    let id = session(&fx, &fx.sessions(), &["front", "tool"]);
    let phases = [
        "snapshot.begin",
        "snapshot.ref@front",
        "snapshot.ref@tool",
        "snapshot.capture@tool",
        "snapshot.verify",
        "snapshot.reread@front",
        "snapshot.finish",
    ];
    for phase in phases {
        {
            let s = fx.sessions();
            s.arm(stop(phase));
            let e = take(&s, &ask(&id)).unwrap_err();
            assert_eq!(detail_str(&e, "phase"), phase.split('@').next(), "{e:?}");
        }
        let open = open_snapshots(&fx);
        assert_eq!(
            open.len(),
            usize::from(phase != "snapshot.begin"),
            "{phase}"
        );
        assert!(
            open.iter().all(|r| r.state == SnapshotState::Capturing
                && r.manifest.is_none()
                && r.pins.len() == 2),
            "{phase}: {open:?}"
        );

        restart(&mut fx);
        let s = fx.sessions();
        s.recover().unwrap();
        let expected: Vec<_> = open
            .into_iter()
            .map(|r| (r.request.id, ReleaseReason::Interrupted))
            .collect();
        assert_eq!(swept(&s), expected, "{phase}");
        assert_nothing_left(&fx);
    }
    take(&fx.sessions(), &strict(&id)).unwrap();
}

/// A request that panicked leaves its capture open in a daemon that goes on.
/// A sweep lists it, like one that is still running, and decides only once
/// it holds the session's queue.
#[test]
fn a_sweep_takes_an_abandoned_capture_and_leaves_one_that_verified_meanwhile() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    s.arm(stop("snapshot.verify"));
    take(&s, &ask(&id)).unwrap_err();
    let left = open_snapshots(&fx)[0].request.id.clone();
    assert_eq!(swept(&s), [(left, ReleaseReason::Interrupted)]);
    assert_nothing_left(&fx);

    let now = SystemTime::now();
    let mut listed = Vec::new();
    let got = take_while(&s, &ask(&id), &["snapshot.verify"], |_| {
        listed = s.due_snapshots(now).unwrap()
    })
    .unwrap();
    assert_eq!(
        listed,
        [(got.request.id.clone(), id)],
        "it was still open when the sweep looked"
    );
    assert!(s.release_if_due(&got.request.id, now).unwrap().is_none());
    assert_eq!(open_snapshots(&fx), [got]);
}

#[test]
fn a_release_cut_off_anywhere_is_finished_at_the_next_start() {
    let mut fx = Fx::new();
    let id = session(&fx, &fx.sessions(), &["front", "tool"]);
    for phase in [
        "snapshot.unref@front",
        "snapshot.unref@tool",
        "snapshot.unpin",
    ] {
        let got = {
            let s = fx.sessions();
            let got = take(&s, &ask(&id)).unwrap();
            s.arm(stop(phase));
            s.release_snapshot(&got.request.id, ReleaseReason::Dropped)
                .unwrap_err();
            got
        };
        let left = fx.store().snapshot(&got.request.id).unwrap().unwrap();
        assert_eq!(
            (left.state, &left.pins),
            (SnapshotState::Releasing, &got.pins),
            "{phase}: every pin still protects"
        );

        restart(&mut fx);
        assert_eq!(
            swept(&fx.sessions()),
            [(got.request.id, ReleaseReason::Dropped)],
            "{phase}"
        );
        assert_nothing_left(&fx);
    }
}

#[test]
fn a_ref_that_cannot_be_deleted_keeps_every_pin() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let got = take(&s, &ask(&id)).unwrap();
    s.arm(SessionSeam::FailAt {
        phase: "snapshot.unref@tool".into(),
        errno: libc::EIO,
    });
    let half = s
        .release_snapshot(&got.request.id, ReleaseReason::Dropped)
        .unwrap();
    assert_eq!(half.pending.keys().collect::<Vec<_>>(), [&fx.rn("tool")]);
    assert_eq!(
        (half.record.state, half.record.pins.len()),
        (SnapshotState::Releasing, 2)
    );
    assert_eq!(
        (
            snapshot_refs(&fx, "front").len(),
            snapshot_refs(&fx, "tool").len()
        ),
        (0, 1)
    );

    let now = SystemTime::now();
    assert_eq!(
        s.due_snapshots(now).unwrap(),
        [(got.request.id.clone(), id)],
        "the sweep goes on with it"
    );
    let done = s.release_if_due(&got.request.id, now).unwrap().unwrap();
    assert!(!done.already && done.pending.is_empty(), "{done:?}");
    assert_eq!(
        done.record.reason,
        Some(ReleaseReason::Dropped),
        "why it was given up does not change"
    );
    assert_nothing_left(&fx);
    assert!(
        s.release_if_due(&got.request.id, now + 30 * DAY)
            .unwrap()
            .is_none(),
        "a released one is never due"
    );
}

#[test]
fn a_ref_someone_moved_or_deleted_is_not_touched() {
    let fx = Fx::new();
    let other = fx
        .sb
        .commit(&fx.main("front"), &[("later.txt", b"later\n")], "later");
    fx.sb
        .git(&fx.main("front"), &["reset", "-q", "--hard", "HEAD~1"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let got = take(&s, &ask(&id)).unwrap();
    let name = strata_store::snapshot_ref(&got.request.id);
    fx.sb.git(&fx.main("front"), &["update-ref", &name, &other]);
    fx.sb.git(&fx.main("tool"), &["update-ref", "-d", &name]);
    let at = s.snapshot_refs(&got);
    assert_eq!(
        at[&fx.rn("front")],
        SnapshotRefState::Moved {
            actual: commit_oid(&other)
        }
    );
    assert_eq!(at[&fx.rn("tool")], SnapshotRefState::Missing);

    let done = s
        .release_snapshot(&got.request.id, ReleaseReason::Dropped)
        .unwrap();
    assert_eq!(done.record.state, SnapshotState::Released);
    assert_eq!(
        done.moved,
        BTreeMap::from([(fx.rn("front"), commit_oid(&other))])
    );
    assert_eq!(
        snapshot_refs(&fx, "front"),
        [format!("{} {other}", got.request.id)]
    );
}

#[test]
fn a_snapshot_is_due_from_its_expiry_on_and_protects_until_released() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let got = take(
        &s,
        &SnapshotAsk {
            keep: Duration::from_secs(3600),
            ..ask(&id)
        },
    )
    .unwrap();
    let expires = got.request.expires;
    let before = expires - Duration::from_secs(1);
    assert_eq!(s.due_snapshots(before).unwrap(), []);
    assert!(s.release_if_due(&got.request.id, before).unwrap().is_none());
    assert_eq!(
        s.due_snapshots(expires).unwrap(),
        [(got.request.id.clone(), id)]
    );
    assert_eq!(
        s.snapshot_refs(&got)[&fx.rn("tool")],
        SnapshotRefState::Held
    );

    let done = s.release_if_due(&got.request.id, expires).unwrap().unwrap();
    assert_eq!(done.record.reason, Some(ReleaseReason::Expired));
    assert_nothing_left(&fx);
}

/// An operation whose outcome is unknown may still need what the snapshot
/// names, so neither a drop nor the expiry gives it up.
#[test]
fn a_running_or_unknown_publish_holds_its_snapshot() {
    let mut fx = Fx::with(&["tool"]);
    let id = session(&fx, &fx.sessions(), &["tool"]);
    fs::write(ws(&fx, &id, "tool").join("src/index.ts"), b"published\n").unwrap();
    let brief = SnapshotAsk {
        keep: Duration::from_millis(1),
        ..ask(&id)
    };
    let got = take(&fx.sessions(), &brief).unwrap();
    let publish = publish_of(&fx, &got);

    for phase in [PublishPhase::Running, PublishPhase::Unknown] {
        if phase == PublishPhase::Unknown {
            let to = |from, to| {
                fx.store()
                    .set_publish_phase(publish, from, to, None, SystemTime::now())
                    .unwrap()
            };
            assert!(to(PublishPhase::Running, PublishPhase::Unknown));
        }
        let s = fx.sessions();
        let e = s
            .release_snapshot(&got.request.id, ReleaseReason::Dropped)
            .unwrap_err();
        assert_eq!(
            (e.code, reason(&e)),
            (Code::Busy, Some("snapshot_held")),
            "{e:?}"
        );
        let text = format!("{phase:?}").to_lowercase();
        assert_eq!(
            e.detail.unwrap()["held_by"],
            json!([{ "kind": "publish", "id": publish, "phase": text }])
        );
        drop(s);

        restart(&mut fx);
        let e = sweep(&fx.sessions()).remove(0).unwrap_err();
        assert_eq!(
            reason(&e),
            Some("snapshot_held"),
            "expired, and still held after a restart: {e:?}"
        );
        collect_everything(&fx);
        assert_eq!(open_snapshots(&fx), [got.clone()]);
        let cp = checkpoint_of(&fx, &got, "tool");
        assert_eq!(content(&fx, &cp, "src/index.ts").unwrap(), b"published\n");
    }

    fx.store()
        .set_publish_phase(
            publish,
            PublishPhase::Unknown,
            PublishPhase::Done,
            None,
            SystemTime::now(),
        )
        .unwrap();
    assert_eq!(
        swept(&fx.sessions()),
        [(got.request.id, ReleaseReason::Expired)]
    );
    assert_nothing_left(&fx);
}

/// Nothing can settle the move of a removed session any more, so `rm` ends
/// the wait instead of leaving a snapshot nobody can drop.
#[test]
fn an_unknown_move_holds_its_snapshot_until_the_session_is_removed() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let got = take(&s, &ask(&id)).unwrap();
    let (tool, main) = (fx.rn("tool"), fx.main("tool"));
    let head = commit_oid(&fx.sb.commit(&main, &[("up.txt", b"up\n")], "upstream"));
    let base = s.ensure_base(&tool, &head).unwrap();
    s.arm(SessionSeam::FailAt {
        phase: "move.pin".into(),
        errno: libc::EIO,
    });
    let moved = s.move_workspace(&id, &fx.gits[&tool].repo_id(), base, head);
    assert_eq!(moved.unwrap_err().code, Code::Unknown);

    let drop_it = || s.release_snapshot(&got.request.id, ReleaseReason::Dropped);
    let e = drop_it().unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Busy, Some("snapshot_held")),
        "{e:?}"
    );
    let token = ConfirmToken {
        action: Action::RemoveDiscard {
            session: id.clone(),
            kept_trees: vec![],
        },
        issued: Instant::now(),
        nonce: 1,
    };
    s.remove(&id, true, Some(token)).unwrap();
    assert_eq!(drop_it().unwrap().record.state, SnapshotState::Released);
    assert_nothing_left(&fx);
}

/// An unpushed commit and the snapshots of a removed session, which are all
/// that keeps it.
fn last_keepers<const N: usize>(fx: &Fx, s: &Sessions<'_>) -> (CommitOid, [SnapshotId; N]) {
    let main = fx.main("tool");
    let files: &[(&str, &[u8])] = &[("only.txt", b"only here\n")];
    let only = fx.sb.commit(&main, files, "unpushed");
    let id = session_at(fx, s, &["tool"], &only);
    let snaps = [(); N].map(|()| take(s, &ask(&id)).unwrap().request.id);
    s.remove(&id, false, None).unwrap();
    fx.sb.git(&main, &["reset", "-q", "--hard", "HEAD~1"]);
    (commit_oid(&only), snaps)
}

#[test]
fn giving_up_the_last_ref_of_an_unpushed_commit_says_so() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let (only, [first, second]) = last_keepers(&fx, &s);

    let done = s.release_snapshot(&first, ReleaseReason::Dropped).unwrap();
    assert!(
        done.unreferenced.is_empty(),
        "the other snapshot keeps it: {done:?}"
    );
    let done = s.release_snapshot(&second, ReleaseReason::Dropped).unwrap();
    assert_eq!(done.unreferenced, BTreeMap::from([(fx.rn("tool"), only)]));
}

/// The release that deleted the ref was cut off before it could say anything,
/// so the one that finishes it says so, although it finds no ref.
#[test]
fn a_release_that_was_cut_off_still_names_the_lost_commit() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let (only, [last]) = last_keepers(&fx, &s);
    s.arm(stop("snapshot.unpin"));
    s.release_snapshot(&last, ReleaseReason::Dropped)
        .unwrap_err();
    assert!(snapshot_refs(&fx, "tool").is_empty());
    let done = s.release_snapshot(&last, ReleaseReason::Dropped).unwrap();
    assert_eq!(done.unreferenced, BTreeMap::from([(fx.rn("tool"), only)]));
}

/// A repo taken out of the config cannot be asked, so its snapshots wait
/// with their pins until it is back.
#[test]
fn a_repo_missing_from_the_config_keeps_its_snapshots_waiting() {
    let fx = Fx::new();
    let id = session(&fx, &fx.sessions(), &["front", "tool"]);
    let got = take(&fx.sessions(), &ask(&id)).unwrap();

    let without = |name: &str| {
        let mut config = fx.config.clone();
        config.repos.remove(&fx.rn(name));
        let mut gits: BTreeMap<_, _> = fx
            .config
            .repos
            .iter()
            .map(|(n, r)| (n.clone(), fx.sb.open(&r.path)))
            .collect();
        gits.remove(&fx.rn(name));
        (config, gits)
    };
    let (config, gits) = without("front");
    let fewer = Sessions::open(&config, &gits, fx.store(), &fx.lock, &fx.env, &fx.before).unwrap();
    let half = fewer
        .release_snapshot(&got.request.id, ReleaseReason::Dropped)
        .unwrap();
    assert_eq!(
        half.pending.keys().collect::<Vec<_>>(),
        [&fx.rn("front")],
        "{half:?}"
    );
    assert_eq!(
        (half.record.state, half.record.pins.len()),
        (SnapshotState::Releasing, 2)
    );
    let stuck = sweep(&fewer).remove(0).unwrap();
    assert_eq!(
        (stuck.record.state, stuck.pending.len()),
        (SnapshotState::Releasing, 1),
        "{stuck:?}"
    );
    assert_eq!(snapshot_refs(&fx, "front").len(), 1);

    assert_eq!(
        swept(&fx.sessions()),
        [(got.request.id, ReleaseReason::Dropped)]
    );
    assert_nothing_left(&fx);
}
