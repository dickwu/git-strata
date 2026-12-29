use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_types::{Code, RunId, StrataError};

use super::{mkdir, setup};
use crate::storage::lock_manifest;
use crate::{
    FlowSnapshot, HandoffFile, Layout, Manifest, PruneOptions, PruneReport, ReviewRequest,
    ReviewVerdict, RunState, SkipReason, Timestamp, prune,
};

const DAY: Duration = Duration::from_secs(86_400);
const SECOND: Duration = Duration::from_secs(1);

fn edit(run: &Layout, change: impl FnOnce(&mut Manifest)) {
    run.update_manifest(|m| {
        change(m);
        Ok(())
    })
    .unwrap();
}

fn standalone(run: &Layout) -> SystemTime {
    mkdir(&run.flow());
    edit(run, |m| m.session = None);
    run.read_manifest().unwrap().updated.0
}

fn close(run: &Layout) -> SystemTime {
    edit(run, |m| {
        m.state = RunState::Closed;
        m.closed_at = Some(m.updated);
    });
    run.read_manifest().unwrap().updated.0
}

fn sweep(root: &Path, now: SystemTime) -> PruneReport {
    prune(root, &PruneOptions::default(), now, |_| Ok(false)).unwrap()
}

#[track_caller]
fn kept(report: PruneReport, run: &Layout, reason: SkipReason) {
    assert!(run.run_dir().is_dir());
    assert!(
        report.pruned.is_empty() && report.would_prune.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].path, run.run_dir().to_str().unwrap());
    assert_eq!(report.skipped[0].reason, reason);
}

#[test]
fn stale_open_requires_strictly_over_thirty_days_and_an_immediately_free_lock() {
    let (temp, run) = setup();
    let boundary = standalone(&run) + DAY * 30;
    kept(sweep(temp.path(), boundary), &run, SkipReason::Open);
    let now = boundary + SECOND;
    let dry = PruneOptions {
        dry_run: true,
        ..Default::default()
    };
    let preview = || prune(temp.path(), &dry, now, |_| panic!("standalone")).unwrap();
    assert_eq!(preview().would_prune, [run.run_id().clone()]);
    assert!(!run.run_lock().exists());
    let held = lock_manifest(&run.run_lock(), Duration::ZERO).unwrap();
    kept(preview(), &run, SkipReason::RunnerLocked);
    kept(sweep(temp.path(), now), &run, SkipReason::RunnerLocked);
    drop(held);
    assert_eq!(sweep(temp.path(), now).pruned, [run.run_id().clone()]);
    assert!(!run.run_dir().exists());
}

#[test]
fn only_absent_or_known_terminal_flow_allows_cleanup() {
    let (temp, run) = setup();
    standalone(&run);
    let now = close(&run) + DAY * 15;
    let check = |reason| kept(sweep(temp.path(), now), &run, reason);
    let flow = |version, state| {
        let header =
            json!({"schema_version":version, "run_id":run.run_id(), "state":state, "seq":4});
        fs::write(run.run_json(), header.to_string()).unwrap();
    };
    for state in ["waiting_human", "parked", "running", "queued"] {
        flow(1, state);
        check(SkipReason::FlowActive);
        flow(2, state);
        check(SkipReason::FlowActive);
    }
    flow(3, "completed");
    check(SkipReason::InvalidFlow);
    flow(1, "unknown");
    check(SkipReason::InvalidFlow);
    for malformed in ["{", "{}", r#"{"state":"failed"}"#] {
        fs::write(run.run_json(), malformed).unwrap();
        check(SkipReason::InvalidFlow);
    }
    fs::write(
        run.run_json(),
        json!([1, run.run_id(), "completed"]).to_string(),
    )
    .unwrap();
    check(SkipReason::InvalidFlow);
    fs::write(run.run_json(), vec![b' '; 256 * 1024 + 1]).unwrap();
    check(SkipReason::InvalidFlow);
    fs::remove_file(run.run_json()).unwrap();
    symlink("missing", run.run_json()).unwrap();
    check(SkipReason::InvalidFlow);
    fs::remove_file(run.run_json()).unwrap();
    fs::remove_dir(run.flow()).unwrap();
    symlink(temp.path(), run.flow()).unwrap();
    check(SkipReason::InvalidFlow);
    fs::remove_file(run.flow()).unwrap();
    mkdir(&run.flow());
    flow(1, "completed");
    assert_eq!(sweep(temp.path(), now).pruned, [run.run_id().clone()]);
}

#[test]
fn every_final_flow_state_allows_cleanup() {
    for version in [1, 2] {
        for state in ["completed", "failed", "canceled"] {
            let (temp, run) = setup();
            standalone(&run);
            let now = close(&run) + DAY * 15;
            let header =
                json!({"schema_version":version, "run_id":run.run_id(), "state":state, "seq":4});
            fs::write(run.run_json(), header.to_string()).unwrap();
            let report = sweep(temp.path(), now);
            assert_eq!(report.pruned, [run.run_id().clone()], "{state}: {report:?}");
        }
    }
}

#[test]
fn live_or_unknown_session_is_protected_and_a_gone_session_starts_its_own_clock_once() {
    let (temp, run) = setup();
    let now = close(&run) + DAY * 20;
    let snapshot = run.read_manifest().unwrap();
    let options = PruneOptions::default();
    let live = prune(temp.path(), &options, now, |id| {
        assert_eq!(Some(id), snapshot.session.as_ref());
        Ok(true)
    })
    .unwrap();
    kept(live, &run, SkipReason::SessionExists);
    let unavailable = prune(temp.path(), &options, now, |_| {
        Err(StrataError::new(Code::Busy, "busy"))
    })
    .unwrap();
    kept(unavailable, &run, SkipReason::SessionLookup);
    let dry = PruneOptions {
        dry_run: true,
        ..Default::default()
    };
    let preview = prune(temp.path(), &dry, now, |_| Ok(false)).unwrap();
    kept(preview, &run, SkipReason::Retained);
    assert_eq!(run.read_manifest().unwrap(), snapshot);
    kept(sweep(temp.path(), now), &run, SkipReason::Retained);
    let observed = Manifest {
        session_gone_at: Some(Timestamp(now)),
        ..snapshot
    };
    assert_eq!(run.read_manifest().unwrap(), observed);
    let inode = fs::metadata(run.manifest()).unwrap().ino();
    let boundary = now + DAY * 14;
    kept(sweep(temp.path(), boundary), &run, SkipReason::Retained);
    assert_eq!(fs::metadata(run.manifest()).unwrap().ino(), inode);
    let later = boundary + SECOND;
    let seen = Cell::new(false);
    let reappeared = prune(temp.path(), &options, later, |_| Ok(seen.replace(true))).unwrap();
    kept(reappeared, &run, SkipReason::SessionExists);
    assert_eq!(sweep(temp.path(), later).pruned, [run.run_id().clone()]);
}

#[test]
fn expiry_uses_later_close_and_custom_keep_days() {
    let (temp, run) = setup();
    let updated = run.read_manifest().unwrap().updated;
    // A fresh open still records disappearance, without refreshing updated.
    kept(sweep(temp.path(), updated.0 + DAY), &run, SkipReason::Open);
    let m = run.read_manifest().unwrap();
    assert_eq!(m.updated, updated);
    assert_eq!(m.session_gone_at, Some(Timestamp(updated.0 + DAY)));
    let closed = updated.0 + DAY * 2;
    edit(&run, |m| {
        m.state = RunState::Closed;
        m.closed_at = Some(Timestamp(closed));
        m.retention.keep_days = 42;
    });
    let boundary = closed + DAY * 42;
    kept(sweep(temp.path(), boundary), &run, SkipReason::Retained);
    assert_eq!(
        sweep(temp.path(), boundary + SECOND).pruned,
        [run.run_id().clone()]
    );
}

#[test]
fn count_ranks_closed_runs_only_and_does_not_override_a_live_session() {
    let (temp, run) = setup();
    let now = standalone(&run) + DAY * 31;
    edit(&run, |m| m.retention.keep_days = 60);
    let template = run.read_manifest().unwrap();
    let mut ids = Vec::new();
    for i in 0..52u8 {
        let id = format!(
            "r-aaaaaaaa{}{}",
            (b'a' + i / 26) as char,
            (b'a' + i % 26) as char
        );
        let child = Layout::new(temp.path(), RunId::try_from(id).unwrap());
        let mut m = template.clone();
        m.root = child.run_dir().to_owned();
        m.run_id = child.run_id().clone();
        m.state = RunState::Closed;
        m.closed_at = Some(Timestamp(now - SECOND * u32::from(i)));
        if i == 51 {
            m.session = Some("s-aaaaaaaa".to_owned().try_into().unwrap());
        }
        mkdir(child.run_dir());
        child.create_manifest(&m).unwrap();
        ids.push(m.run_id);
    }
    let report = prune(temp.path(), &PruneOptions::default(), now, |_| Ok(true)).unwrap();
    assert_eq!(report.pruned, [ids[50].clone()]);
    assert_eq!(report.skipped.len(), 52);
    assert!(run.run_dir().is_dir());
    assert!(Layout::new(temp.path(), ids[51].clone()).run_dir().is_dir());
}

#[test]
fn stale_scan_cannot_delete_a_changed_or_locked_manifest() {
    let (temp, run) = setup();
    let now = close(&run) + DAY * 50;
    edit(&run, |m| m.session_gone_at = m.closed_at);
    let held = lock_manifest(&run.lock(), Duration::ZERO).unwrap();
    kept(sweep(temp.path(), now), &run, SkipReason::ManifestLocked);
    drop(held);
    let changed = Cell::new(false);
    let report = prune(temp.path(), &PruneOptions::default(), now, |_| {
        if !changed.replace(true) {
            edit(&run, |m| m.retention.keep_days = 100);
        }
        Ok(false)
    })
    .unwrap();
    kept(report, &run, SkipReason::ManifestChanged);
    kept(sweep(temp.path(), now), &run, SkipReason::Retained);
}

// The flow codec lives one layer up. Use the request fixture as a bounded
// stand-in for the run here so the selector can interleave a replacement.
fn snapshot_source() -> (tempfile::TempDir, Layout) {
    let temp = tempfile::tempdir().unwrap();
    let mut manifest = Manifest::decode(super::MANIFEST).unwrap();
    let run = Layout::new(
        &temp.path().canonicalize().unwrap(),
        manifest.run_id.clone(),
    );
    manifest.root = run.run_dir().to_owned();
    let slot = run.review(2, "code").unwrap();
    for dir in [
        run.run_dir().parent().unwrap(),
        run.run_dir(),
        &run.flow(),
        &run.reviews(),
        slot.dir(),
    ] {
        mkdir(dir);
    }
    run.create_manifest(&manifest).unwrap();
    fs::write(run.run_lock(), b"123\nold runner\n").unwrap();
    fs::write(run.run_json(), super::REQUEST).unwrap();
    fs::write(run.flow().join("resolved.json"), b"{}").unwrap();
    run.write_review_request(&ReviewRequest::decode(super::REQUEST).unwrap())
        .unwrap();
    run.write_review_verdict(&ReviewVerdict::decode(super::REVIEW_VERDICT).unwrap())
        .unwrap();
    (temp, run)
}

fn snapshot(run: &Layout) -> crate::Result<FlowSnapshot<ReviewRequest>> {
    run.with_flow_snapshot(|r: &ReviewRequest| Ok(Some((r.round, r.scope.clone()))), Ok)
        .map(Option::unwrap)
}

#[test]
fn snapshot_probes_first_and_only_takes_existing_locks_in_prune_order() {
    let (_temp, run) = snapshot_source();
    let paths = [run.run_lock(), run.lock(), run.run_json(), run.manifest()];
    let contents = || {
        paths.each_ref().map(|p| {
            let m = fs::metadata(p).unwrap();
            (
                m.ino(),
                m.mode(),
                m.modified().unwrap(),
                fs::read(p).unwrap(),
            )
        })
    };
    let before = contents();
    let snap = snapshot(&run).unwrap();
    assert_eq!(snap.manifest, run.read_manifest().unwrap());
    assert_eq!(snap.request, snap.run);
    assert_eq!(snap.verdict.round, snap.run.round);
    assert_eq!(snap.resolved, b"{}");
    for path in [run.run_lock(), run.lock()] {
        let held = crate::storage::open_lock(&path, false).unwrap();
        held.try_lock().unwrap();
        assert!(
            run.with_flow_snapshot::<ReviewRequest, _>(|_| Ok(None), Ok)
                .unwrap()
                .is_none()
        );
        assert_eq!(snapshot(&run).err().unwrap().code, Code::Busy);
    }
    assert!(contents() == before);
    fs::remove_file(run.lock()).unwrap();
    let held = lock_manifest(&run.run_lock(), Duration::ZERO).unwrap();
    assert_eq!(snapshot(&run).err().unwrap().code, Code::Busy);
    drop(held);
    assert_eq!(snapshot(&run).err().unwrap().code, Code::NoSuchPath);
    assert!(!run.lock().exists());
    fs::remove_file(run.run_lock()).unwrap();
    assert!(snapshot(&run).is_err());
    assert!(!run.run_lock().exists());
}

#[test]
fn snapshot_discards_in_place_edits_and_same_byte_replacements_during_selection() {
    for change in ["edit", "replace", "move"] {
        let (_temp, run) = snapshot_source();
        let result = run.with_flow_snapshot(
            |r: &ReviewRequest| {
                match change {
                    "edit" => fs::write(run.run_json(), b"{").unwrap(),
                    "replace" => {
                        let tmp = run.flow().join("replacement");
                        fs::copy(run.run_json(), &tmp).unwrap();
                        fs::rename(tmp, run.run_json()).unwrap();
                    }
                    _ => {
                        let old = run.run_dir().join("old-flow");
                        fs::rename(run.flow(), &old).unwrap();
                        mkdir(&run.flow());
                        for name in ["run.lock", "run.json", "resolved.json"] {
                            fs::rename(old.join(name), run.flow().join(name)).unwrap();
                        }
                    }
                }
                Ok(Some((r.round, r.scope.clone())))
            },
            Ok,
        );
        assert!(result.is_err(), "{change}");
    }
}

#[test]
fn snapshot_rechecks_names_and_holds_both_locks_through_inspection() {
    let (_temp, run) = snapshot_source();
    let slot = run.review(2, "code").unwrap();
    for path in [
        run.run_lock(),
        run.lock(),
        run.run_json(),
        run.manifest(),
        run.flow().join("resolved.json"),
        slot.request(),
        slot.verdict(),
    ] {
        let result = run.with_flow_snapshot(
            |r: &ReviewRequest| Ok(Some((r.round, r.scope.clone()))),
            |_| {
                for lock in [run.run_lock(), run.lock()] {
                    let probe = fs::File::open(lock).unwrap();
                    assert!(matches!(
                        probe.try_lock(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                }
                // Atomic replacement with identical bytes must invalidate
                // both a locked source and an ordinary document.
                let tmp = path.with_extension("tmp");
                fs::copy(&path, &tmp).unwrap();
                fs::rename(tmp, &path).unwrap();
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().code, Code::Drift);
        snapshot(&run).unwrap();
    }
}

#[test]
fn snapshot_never_follows_aliases_or_reads_an_oversized_document() {
    let (temp, run) = snapshot_source();
    let slot = run.review(2, "code").unwrap();
    for path in [
        run.run_lock(),
        run.lock(),
        run.run_json(),
        run.manifest(),
        run.flow().join("resolved.json"),
        slot.request(),
        slot.verdict(),
        slot.dir().to_owned(),
        run.reviews(),
        run.flow(),
        run.run_dir().to_owned(),
        run.run_dir().parent().unwrap().to_owned(),
    ] {
        let other = temp.path().join("aside");
        fs::rename(&path, &other).unwrap();
        symlink(&other, &path).unwrap();
        assert!(snapshot(&run).is_err(), "{path:?}");
        fs::remove_file(&path).unwrap();
        fs::rename(&other, &path).unwrap();
        if path.is_file() {
            fs::hard_link(&path, &other).unwrap();
            assert!(snapshot(&run).is_err(), "{path:?}");
            fs::remove_file(&other).unwrap();
        }
    }
    for (path, limit) in [
        (run.run_json(), ReviewRequest::MAX_BYTES),
        (run.manifest(), Manifest::MAX_BYTES),
        (run.flow().join("resolved.json"), Manifest::MAX_BYTES),
        (slot.request(), ReviewRequest::MAX_BYTES),
        (slot.verdict(), ReviewVerdict::MAX_BYTES),
    ] {
        let original = fs::read(&path).unwrap();
        let mut padded = original.clone();
        padded.resize(limit, b' ');
        fs::write(&path, &padded).unwrap();
        snapshot(&run).unwrap();
        padded.push(b' ');
        fs::write(&path, &padded).unwrap();
        assert_eq!(snapshot(&run).err().unwrap().code, Code::TooLarge);
        fs::write(path, original).unwrap();
    }
}
