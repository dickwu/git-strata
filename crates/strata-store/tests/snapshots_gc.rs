//! What a snapshot names survives gc and the archiver until it is released,
//! whichever of the two commits first (store.md, "Schema v9").
mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use strata_store::*;
use strata_types::{BaseGen, BlobId, CheckpointId, Code};
use support::snap::*;
use support::world::{ChildProc, child_env, env_path, say, spawn_child, t, wait_go};
use support::*;

/// No age floor: a file made just now may be reclaimed.
fn no_floor(s: &Store) {
    s.arm(Seam::AgeFloor { secs: 0 });
}

fn count(env: &Env, sql: &str) -> i64 {
    let (c, _) = raw(&env.db(), false);
    c.query_row(sql, (), |r| r.get(0)).unwrap()
}

fn has_gen(s: &Store, g: &BaseGen) -> bool {
    let (row, dir) = (s.has_base_gen(g).unwrap(), s.base_dir(g).join("f").exists());
    assert_eq!(row, dir, "row and directory of {g:?} go together");
    row
}

fn blob_of(s: &Store, seen: &SessionRecord, cp: CheckpointId) -> BlobId {
    let cp = s.checkpoint(&seen.manifest.id, cp).unwrap();
    match &cp.entries[0].kind {
        strata_types::EntryKind::Added { blob } => blob.clone(),
        other => panic!("{other:?}"),
    }
}

/// Both collectors with nothing kept for its age.
fn gc_all(s: &Store) -> GcReport {
    for repo in ["app", "lib"] {
        let r = s.gc_repo(&name(repo), K0).unwrap();
        assert!(r.error.is_none(), "{r:?}");
    }
    let r = s.gc(K0).unwrap();
    assert!(r.error.is_none(), "{r:?}");
    for repo in ["app", "lib"] {
        s.gc_repo(&name(repo), K0).unwrap();
    }
    r
}

/// A newer generation of both repos, so tree `1` is not kept for being the
/// newest.
fn newer(s: &Store) {
    register(s, &base("app", '9'), 9);
    register(s, &base("lib", '9'), 9);
}

#[test]
fn a_removed_session_stays_while_a_snapshot_names_it() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    let blob = blob_of(&s, &seen, cp);
    ready(&s, "aaaaaaaa", &seen, cp);
    newer(&s);
    remove(&s, &seen.manifest.id);
    no_floor(&s);

    let preview = s.gc_preview(K0, &[]).unwrap();
    assert_eq!((preview.sessions.len(), preview.blobs), (0, 0));
    let report = gc_all(&s);
    assert_eq!((report.sessions, report.blobs), (0, 0), "{report:?}");
    assert!(s.session(&seen.manifest.id).unwrap().is_some());
    assert_eq!(blob_of(&s, &seen, cp), blob);
    s.verify_blob(&blob).unwrap();
    for g in [base("app", '1'), base("lib", '1')] {
        assert!(has_gen(&s, &g));
        assert!(s.deps_set(&g.repo, &g.deps).unwrap().is_some());
    }

    // Past its expiry it still protects: only a release ends that.
    let record = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
    assert!(record.is_expired(SystemTime::now()));
    s.begin_release(&snap("aaaaaaaa"), ReleaseReason::Expired)
        .unwrap();
    assert_eq!(gc_all(&s).sessions, 0, "nor does a release half done");
    assert!(has_gen(&s, &base("lib", '1')));

    s.finish_release(&snap("aaaaaaaa"), t(300)).unwrap();
    let preview = s.gc_preview(K0, &[]).unwrap();
    assert_eq!(preview.sessions, [seen.manifest.id.as_str()]);
    assert_eq!((preview.snapshots, preview.blobs), (1, 1));
    let report = gc_all(&s);
    assert_eq!((report.snapshots, report.sessions, report.blobs), (1, 1, 1));
    assert!(s.session(&seen.manifest.id).unwrap().is_none());
    assert!(!has_gen(&s, &base("app", '1')) && !has_gen(&s, &base("lib", '1')));
    assert_eq!(count(&env, "SELECT count(*) FROM snapshots"), 0);
    assert_eq!(count(&env, "SELECT count(*) FROM snapshot_repos"), 0);
}

/// The pin alone: the workspace left the generation, and no checkpoint, move
/// or age keeps it.
#[test]
fn a_generation_stays_while_only_a_snapshot_names_it() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    register(&s, &base("app", '2'), 2);
    move_to(&s, &seen, &base("app", '2'), 'e');
    newer(&s);
    no_floor(&s);

    gc_all(&s);
    assert!(has_gen(&s, &base("app", '1')));
    release(&s, "aaaaaaaa", ReleaseReason::Failed, 300);
    gc_all(&s);
    assert!(!has_gen(&s, &base("app", '1')));
    assert!(has_gen(&s, &base("app", '2')), "the workspace is there");
}

/// gc chose its victims before the pin was written. The row check in its
/// delete transaction sees the pin, and the directory is still whole.
#[test]
fn gc_that_already_chose_a_generation_leaves_it_to_a_new_snapshot() {
    let env = env();
    let s = env.open();
    register(&s, &base("app", '1'), 1);
    register(&s, &base("lib", '1'), 1);
    register(&s, &base("app", '2'), 2);
    newer(&s);
    no_floor(&s);
    s.arm(Seam::GcPauseBeforeRows);
    thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc_repo(&name("app"), K0));
        s.wait_paused();
        let seen = session(&env, &s, "aaaaaaaa");
        s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
            .unwrap();
        // leave the pin as the only thing that names tree 1
        move_to(&s, &seen, &base("app", '2'), 'e');
        s.release();
        let report = gc.join().unwrap().unwrap();
        assert!(report.error.is_none(), "{report:?}");
        assert_eq!(report.base_gens, 0, "{report:?}");
    });
    assert!(has_gen(&s, &base("app", '1')));
    let pins = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap().pins;
    assert_eq!(pins[&name("app")].base, base("app", '1'));
}

/// The other order: gc's delete commits first. It only ever takes a session
/// that was removed, and a capture of one is refused before it looks for a
/// base that may be gone.
#[test]
fn a_capture_after_the_delete_finds_no_session_to_pin() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    // The session goes together with its last checkpoint: only with a second
    // one is there a moment between two transactions.
    checkpoint(&s, &seen, b"edited");
    checkpoint(&s, &seen, b"edited again");
    newer(&s);
    remove(&s, &seen.manifest.id);
    no_floor(&s);
    s.arm(Seam::GcBatchRows { rows: 1 });
    s.arm(Seam::GcPauseAfterBatch { n: 1 });
    let refused = || {
        s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
            .unwrap_err()
    };
    thread::scope(|sc| {
        let gc = sc.spawn(|| s.gc(K0));
        s.wait_paused();
        let left = count(&env, "SELECT count(*) FROM checkpoints");
        let half = refused();
        s.release();
        assert!(gc.join().unwrap().unwrap().error.is_none());
        assert_eq!(left, 1, "gc stopped in the middle of the session");
        assert_reason(&half, Code::InvalidInput, "lifecycle");
    });
    assert!(s.session(&seen.manifest.id).unwrap().is_none());
    assert_eq!(refused().code, Code::NoSuchSession);
    assert!(s.snapshots(None, true).unwrap().is_empty());
}

/// Snapshots taken and dropped while both collectors run without a pause.
/// Every snapshot that is ready finds everything it names.
#[test]
fn snapshots_race_both_collectors() {
    const ROUNDS: u32 = 12;
    let env = env();
    let s = env.open();
    session(&env, &s, "aaaaaaaa");
    newer(&s);
    no_floor(&s);
    let done = AtomicBool::new(false);
    thread::scope(|sc| {
        let collector = |run: fn(&Store) -> Result<GcReport>| {
            let (s, done) = (&s, &done);
            move || {
                let mut runs = 0;
                while !done.load(Ordering::Acquire) {
                    match run(s) {
                        Ok(r) => assert!(r.error.is_none(), "{r:?}"),
                        // the other collector has the gc lock
                        Err(e) => assert_reason(&e, strata_types::Code::Busy, "gc_running"),
                    }
                    runs += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                runs
            }
        };
        let gc = sc.spawn(collector(|s| s.gc(K0)));
        let per_repo = sc.spawn(collector(|s| s.gc_repo(&name("app"), K0)));
        let taken = sc.spawn(|| {
            for n in 0..ROUNDS {
                let letter = char::from(b'a' + n as u8);
                let id = letter.to_string().repeat(8);
                // the session of round `b` exists from the start
                let seen = session(&env, &s, &format!("{letter}zzzzzzz"));
                let bytes = format!("round {n}");
                let cp = loop {
                    match try_checkpoint(&s, &seen, bytes.as_bytes()) {
                        Ok(cp) => break cp,
                        Err(e) => assert_reason(&e, strata_types::Code::Corrupt, "blob_missing"),
                    }
                };
                ready(&s, &id, &seen, cp);
                remove(&s, &seen.manifest.id);
                thread::sleep(Duration::from_millis(3));
                let blob = blob_of(&s, &seen, cp);
                s.verify_blob(&blob).unwrap();
                assert!(has_gen(&s, &base("app", '1')), "round {n}");
                release(&s, &id, ReleaseReason::Dropped, 300);
            }
        });
        let verdict = taken.join();
        done.store(true, Ordering::Release);
        let runs = (gc.join().unwrap(), per_repo.join().unwrap());
        verdict.unwrap();
        assert!(runs.0 > 1 && runs.1 > 1, "the collectors ran: {runs:?}");
    });
    gc_all(&s);
    assert_eq!(count(&env, "SELECT count(*) FROM snapshots"), 0);
    assert_eq!(count(&env, "SELECT count(*) FROM sessions"), 1);
}

#[test]
fn a_released_record_goes_after_keep_and_its_live_session_stays() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    ready(&s, "aaaaaaaa", &seen, cp);
    ready(&s, "bbbbbbbb", &seen, cp);
    release(&s, "aaaaaaaa", ReleaseReason::Dropped, 300);
    let forever = Duration::from_secs(100 * 365 * 86_400);
    assert_eq!(s.gc(forever).unwrap().snapshots, 0);
    assert_eq!(s.gc_preview(K0, &[]).unwrap().snapshots, 1);
    assert_eq!(s.gc(K0).unwrap().snapshots, 1);
    let left = s.snapshots(None, true).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].request.id, snap("bbbbbbbb"));
    assert_eq!(left[0].manifest.as_ref().unwrap().repos.len(), 2);
    assert!(s.session(&seen.manifest.id).unwrap().is_some());
}

/// A removed session takes its released records along, however young they
/// are, and the preview says so. A young record of a live session stays.
#[test]
fn the_preview_counts_a_young_record_that_goes_with_its_session() {
    let env = env();
    let s = env.open();
    for (id, gone) in [("aaaaaaaa", true), ("bbbbbbbb", false)] {
        let seen = session(&env, &s, id);
        let cp = checkpoint(&s, &seen, b"edited");
        ready(&s, id, &seen, cp);
        s.begin_release(&snap(id), ReleaseReason::Dropped).unwrap();
        s.finish_release(&snap(id), SystemTime::now()).unwrap();
        if gone {
            remove(&s, &seen.manifest.id);
        }
    }
    let day = Duration::from_secs(86_400);
    let preview = s.gc_preview(day, &[]).unwrap();
    assert_eq!((preview.sessions.len(), preview.snapshots), (1, 1));
    let report = s.gc(day).unwrap();
    assert_eq!((report.sessions, report.snapshots), (1, 1), "{report:?}");
    let left = s.snapshots(None, true).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].request.id, snap("bbbbbbbb"));
}

#[test]
fn the_archiver_leaves_a_session_a_snapshot_names() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cp = checkpoint(&s, &seen, b"edited");
    ready(&s, "aaaaaaaa", &seen, cp);
    remove(&s, &seen.manifest.id);
    let cfg = ArchiveConfig {
        retention_secs: 0,
        compact: false,
        ..ArchiveConfig::default()
    };
    let run = || {
        s.archive_cold_sessions(&cfg, t(1_000_000), &|| false)
            .unwrap()
    };
    let report = run();
    assert_eq!(
        (report.reclaimed_candidates, report.archived_sessions),
        (0, 0)
    );
    assert!(s.session(&seen.manifest.id).unwrap().is_some());

    release(&s, "aaaaaaaa", ReleaseReason::Dropped, 300);
    assert_eq!(run().archived_sessions, 1);
    assert!(s.session(&seen.manifest.id).unwrap().is_none());
    let kept = s.get_archived_session(&seen.manifest.id).unwrap();
    assert_eq!(kept.unwrap().manifest.repos.len(), 2);
    assert!(s.snapshots(None, true).unwrap().is_empty());
}

/// The pinned checkpoint has no list of its own: it shares that of an older
/// one (store.md §4.4d), which no pin names.
#[test]
fn a_pinned_checkpoint_keeps_the_list_it_shares() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    let cps = [(); 2].map(|()| checkpoint(&s, &seen, b"edited"));
    let shared = "SELECT count(*) FROM checkpoint_overlay_refs";
    assert_eq!(count(&env, shared), 1);
    ready(&s, "aaaaaaaa", &seen, cps[1]);
    remove(&s, &seen.manifest.id);
    no_floor(&s);
    s.arm(Seam::GcBatchRows { rows: 1 });

    let report = gc_all(&s);
    assert_eq!((report.checkpoints, report.blobs), (0, 0), "{report:?}");
    for cp in cps {
        s.verify_blob(&blob_of(&s, &seen, cp)).unwrap();
    }
    release(&s, "aaaaaaaa", ReleaseReason::Dropped, 300);
    let report = gc_all(&s);
    assert_eq!((report.snapshots, report.sessions), (1, 1), "{report:?}");
    assert_eq!((report.checkpoints, report.overlay_entries), (2, 1));
    assert_eq!(report.blobs, 1);
    s.quick_check().unwrap();
}

fn child(env: &Env) -> ChildProc {
    let e = child_env(env);
    let refs: Vec<(&str, &str)> = e.iter().map(|(k, v)| (*k, v.as_str())).collect();
    spawn_child("open_capture_child", &refs)
}

/// Child: open a capture, then wait to be killed.
#[test]
fn open_capture_child() {
    if !is_child() {
        return;
    }
    let s = Store::open(&env_path("STRATA_ROOT"), &[&env_path("STRATA_CHECKOUT")]).unwrap();
    let seen = s.session(&session_id("aaaaaaaa")).unwrap().unwrap();
    s.begin_snapshot(&request("aaaaaaaa", &seen), &seen)
        .unwrap();
    say("PINNED");
    wait_go();
}

/// A process that dies in the middle of a capture leaves its pins, and they
/// protect until recovery gives the capture up.
#[test]
fn the_pins_of_a_killed_capture_survive_and_can_be_released() {
    let env = env();
    let s = env.open();
    let seen = session(&env, &s, "aaaaaaaa");
    s.close().unwrap();
    let mut p = child(&env);
    p.wait_for("PINNED");
    p.sigkill();

    let s = env.open();
    let left = s.snapshot(&snap("aaaaaaaa")).unwrap().unwrap();
    assert_eq!(
        (left.state, left.manifest.clone(), left.pins.len()),
        (SnapshotState::Capturing, None, 2)
    );
    register(&s, &base("app", '2'), 2);
    move_to(&s, &seen, &base("app", '2'), 'e');
    newer(&s);
    no_floor(&s);
    gc_all(&s);
    assert!(has_gen(&s, &base("app", '1')));
    let gone = release(&s, "aaaaaaaa", ReleaseReason::Interrupted, 300);
    assert_eq!(gone.reason, Some(ReleaseReason::Interrupted));
    gc_all(&s);
    assert!(!has_gen(&s, &base("app", '1')));
}
