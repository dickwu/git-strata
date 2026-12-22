//! Snapshots and every collector (session.md, "Snapshots"): the store gc, the
//! base gc and git's own, once the session is gone and while captures run.
//! The store tests cover the single interleavings.

mod support;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use strata_session::{Sessions, SnapshotRefState};
use strata_store::{Lifecycle, ReleaseReason, SnapshotRecord, SnapshotState};
use strata_types::{Action, CommitOid, ConfirmToken, SessionId};
use support::snap::*;
use support::*;

/// `rm --discard`, as a human confirms it.
fn discard(s: &Sessions<'_>, id: &SessionId) {
    let action = Action::RemoveDiscard {
        session: id.clone(),
        kept_trees: vec![],
    };
    let token = ConfirmToken {
        action,
        issued: Instant::now(),
        nonce: 1,
    };
    s.remove(id, true, Some(token)).unwrap();
}

/// Everything the manifest names is there: each commit, each base generation
/// with its files and deps set, each checkpoint with its blobs.
fn assert_whole(fx: &Fx, record: &SnapshotRecord) {
    let store = fx.store();
    for (name, row) in &record.manifest.as_ref().unwrap().repos {
        let at = format!("{} {name}", record.request.id);
        assert!(
            has_object(fx, name.as_str(), row.head.as_str()),
            "{at}: commit"
        );
        assert!(store.has_base_gen(&row.base).unwrap(), "{at}: base row");
        assert!(
            store.base_dir(&row.base).join("package.json").is_file(),
            "{at}: base files"
        );
        assert!(
            store.manifest(name, &row.base.tree).unwrap().is_some(),
            "{at}: base manifest"
        );
        assert!(
            store.deps_dir(name, &row.base.deps).is_dir(),
            "{at}: deps set"
        );
        if row.checkpoint.is_some() {
            let cp = checkpoint_of(fx, record, name.as_str());
            for entry in &cp.entries {
                content(fx, &cp, entry.path.as_str());
            }
        }
    }
}

#[test]
fn a_ready_snapshot_outlives_restart_removal_and_every_collector() {
    let mut fx = Fx::new();
    let main = fx.main("tool");
    let only = fx
        .sb
        .commit(&main, &[("only.txt", b"only here\n")], "unpushed");
    let (id, got) = {
        let s = fx.sessions();
        let id = session_at(&fx, &s, &["front", "tool"], &only);
        fs::write(ws(&fx, &id, "tool").join("src/index.ts"), b"kept\n").unwrap();
        let got = take(&s, &ask(&id)).unwrap();
        fx.sb.git(&main, &["reset", "-q", "--hard", "HEAD~1"]);
        discard(&s, &id);
        (id, got)
    };
    let base = repo(&got, "tool").base.clone();

    for _ in 0..2 {
        fx.close_store();
        fx.reopen_store();
        let s = fx.sessions();
        s.recover().unwrap();
        assert_eq!(swept(&s), [], "a restart gives up no verified snapshot");
        collect_everything(&fx);
        assert_eq!(open_snapshots(&fx), [got.clone()]);
        assert!(
            s.snapshot_refs(&got)
                .values()
                .all(|r| *r == SnapshotRefState::Held)
        );
        assert_whole(&fx, &got);
        assert_eq!(
            fx.store().session(&id).unwrap().unwrap().lifecycle,
            Lifecycle::Removed
        );
    }
    let cp = checkpoint_of(&fx, &got, "tool");
    assert_eq!(content(&fx, &cp, "src/index.ts").unwrap(), b"kept\n");

    // Given up, it protects nothing: the next pass takes everything. (The
    // newest base of a repo always stays, so there has to be a newer one.)
    let head = CommitOid::try_from(fx.sb.head(&main)).unwrap();
    fx.sessions().ensure_base(&fx.rn("tool"), &head).unwrap();
    let done = fx
        .sessions()
        .release_snapshot(&got.request.id, ReleaseReason::Dropped)
        .unwrap();
    assert_eq!(done.record.state, SnapshotState::Released);
    collect_everything(&fx);
    assert!(!has_object(&fx, "tool", &only));
    assert!(!fx.store().base_dir(&base).exists());
    assert_eq!(fx.store().session(&id).unwrap(), None);
    assert_eq!(
        fx.store().snapshot(&got.request.id).unwrap(),
        None,
        "the record goes with the last keep"
    );
}

/// Sets its flag when it goes, so a panicking capture still ends the loop.
struct Finished<'a>(&'a AtomicBool);

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Both store collectors run flat out during each capture. After it the
/// session moves on, and one more collection meets a base that only the
/// snapshot still names.
#[test]
fn collectors_running_during_captures_take_nothing_a_snapshot_names() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let file = ws(&fx, &id, "tool").join("src/index.ts");
    let name = fx.rn("tool");
    let collect = |finished: &AtomicBool| {
        while !finished.load(Ordering::SeqCst) {
            fx.store().gc(Duration::ZERO).unwrap();
            for repo in fx.all() {
                fx.store().gc_repo(&repo, Duration::ZERO).unwrap();
            }
        }
    };
    let mut kept: Vec<SnapshotRecord> = Vec::new();
    for round in 0..4 {
        fs::write(&file, format!("round {round}\n")).unwrap();
        let finished = AtomicBool::new(false);
        let got = std::thread::scope(|scope| {
            scope.spawn(|| collect(&finished));
            let _finished = Finished(&finished);
            take(&s, &ask(&id)).unwrap()
        });
        kept.push(got);

        let up = format!("upstream {round}\n");
        let head = fx
            .sb
            .commit(&fx.main("tool"), &[("up.txt", up.as_bytes())], "upstream");
        let head = CommitOid::try_from(head).unwrap();
        let base = s.ensure_base(&name, &head).unwrap();
        s.move_workspace(&id, &fx.gits[&name].repo_id(), base, head)
            .unwrap();
        if round == 2 {
            let first = kept.remove(0);
            s.release_snapshot(&first.request.id, ReleaseReason::Dropped)
                .unwrap();
        }
        collect_everything(&fx);
        for record in &kept {
            assert_whole(&fx, record);
        }
    }
    let bases: std::collections::BTreeSet<_> = kept
        .iter()
        .map(|r| repo(r, "tool").base.tree.clone())
        .collect();
    assert_eq!(
        (kept.len(), bases.len()),
        (3, 3),
        "one base each, and none is the session's"
    );
    for (round, record) in (1..).zip(&kept) {
        let cp = checkpoint_of(&fx, record, "tool");
        assert_eq!(
            content(&fx, &cp, "src/index.ts").unwrap(),
            format!("round {round}\n").into_bytes()
        );
    }
}
