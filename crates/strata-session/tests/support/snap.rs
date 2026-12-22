//! Helpers of the snapshot tests (session.md, "Snapshots").

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use strata_session::{Layout, Result, SessionSeam, Sessions, SnapshotAsk, SnapshotRelease};
use strata_store::{ReleaseReason, SnapshotRecord, SnapshotState};
use strata_types::{Checkpoint, EntryKind, RepoName, SessionId, SnapshotId, SnapshotRepo};

use super::*;

pub const DAY: Duration = Duration::from_secs(86_400);
/// How long a test waits for a capture to reach a seam under load.
const REACH: Duration = Duration::from_secs(60);

/// A new session that tracks `tracked`; every other repo of `fx` becomes an
/// untracked sibling.
pub fn session(fx: &Fx, s: &Sessions<'_>, tracked: &[&str]) -> SessionId {
    let repos: Vec<RepoName> = tracked.iter().map(|r| fx.rn(r)).collect();
    s.new(None, &repos).unwrap().manifest.id
}

/// A new session of only `repos`, with `tool` at the unpushed commit `base`.
pub fn session_at(fx: &Fx, s: &Sessions<'_>, repos: &[&str], base: &str) -> SessionId {
    let repos: Vec<RepoName> = repos.iter().map(|r| fx.rn(r)).collect();
    let bases = BTreeMap::from([(fx.rn("tool"), base.to_owned())]);
    s.new_at(None, &repos, Layout::Only, None, &bases)
        .unwrap()
        .manifest
        .id
}

/// The workspace directory of one repo of a session.
pub fn ws(fx: &Fx, id: &SessionId, repo: &str) -> PathBuf {
    let record = fx.store().session(id).unwrap().unwrap();
    record.manifest.repos[&fx.rn(repo)].path.clone()
}

pub fn ask(id: &SessionId) -> SnapshotAsk {
    SnapshotAsk {
        session: id.clone(),
        strict: false,
        note: None,
        keep: DAY,
    }
}

pub fn strict(id: &SessionId) -> SnapshotAsk {
    SnapshotAsk {
        strict: true,
        ..ask(id)
    }
}

pub fn take(s: &Sessions<'_>, ask: &SnapshotAsk) -> Result<SnapshotRecord> {
    s.take_snapshot(ask, BTreeMap::new())
}

/// Whatever happens to the test, a capture waiting at a seam goes on.
struct Unpause<'s, 'a>(&'s Sessions<'a>);

impl Drop for Unpause<'_, '_> {
    fn drop(&mut self) {
        self.0.arm(SessionSeam::PauseAt {
            phase: "none".into(),
        });
        self.0.release();
    }
}

/// Take a snapshot, and call `meddle(n)` while it waits at `phases[n]`, one
/// phase after the other.
pub fn take_while(
    s: &Sessions<'_>,
    ask: &SnapshotAsk,
    phases: &[&str],
    meddle: impl FnMut(usize),
) -> Result<SnapshotRecord> {
    while_paused(s, phases, || take(s, ask), meddle)
}

/// Do `work`, and call `meddle(n)` while it waits at `phases[n]`, one phase
/// after the other.
pub fn while_paused<T: Send + std::fmt::Debug>(
    s: &Sessions<'_>,
    phases: &[&str],
    work: impl FnOnce() -> T + Send,
    mut meddle: impl FnMut(usize),
) -> T {
    let pause = |phase: &str| {
        s.arm(SessionSeam::PauseAt {
            phase: phase.into(),
        })
    };
    pause(phases[0]);
    std::thread::scope(|scope| {
        let _go_on = Unpause(s);
        let work = scope.spawn(work);
        for (n, phase) in phases.iter().enumerate() {
            let start = Instant::now();
            while !s.wait_paused_timeout(Duration::from_millis(200)) {
                if work.is_finished() {
                    panic!("it ended before {phase}: {:?}", work.join().unwrap());
                }
                assert!(start.elapsed() < REACH, "it never reached {phase}");
            }
            meddle(n);
            if let Some(next) = phases.get(n + 1) {
                pause(next);
            }
            s.release();
        }
        work.join().unwrap()
    })
}

pub fn repo<'r>(record: &'r SnapshotRecord, name: &str) -> &'r SnapshotRepo {
    let manifest = record
        .manifest
        .as_ref()
        .expect("a verified snapshot has a manifest");
    &manifest.repos[&repo_name(name)]
}

/// The checkpoint a snapshot names for one tracked repo.
pub fn checkpoint_of(fx: &Fx, record: &SnapshotRecord, name: &str) -> Checkpoint {
    let id = repo(record, name)
        .checkpoint
        .expect("a tracked repo has a checkpoint");
    fx.store().checkpoint(&record.request.session, id).unwrap()
}

/// What a checkpoint holds for `path`. `None`: nothing, or a deletion.
pub fn content(fx: &Fx, cp: &Checkpoint, path: &str) -> Option<Vec<u8>> {
    let entry = cp.entries.iter().find(|e| e.path.as_str() == path)?;
    let blob = match &entry.kind {
        EntryKind::Added { blob }
        | EntryKind::Modified { blob }
        | EntryKind::Renamed { blob, .. }
        | EntryKind::Untracked { blob } => blob,
        EntryKind::Deleted => return None,
    };
    Some(fx.store().read_blob(blob, 1 << 20).unwrap())
}

/// `<snapshot> <commit>` of every snapshot ref in one main checkout.
pub fn snapshot_refs(fx: &Fx, repo: &str) -> Vec<String> {
    let format = "--format=%(refname:lstrip=3) %(objectname)";
    let out = fx.sb.git(
        &fx.main(repo),
        &["for-each-ref", format, "refs/strata/snapshots/"],
    );
    out.lines().map(str::to_owned).collect()
}

/// Every unreleased snapshot.
pub fn open_snapshots(fx: &Fx) -> Vec<SnapshotRecord> {
    fx.store().snapshots(None, false).unwrap()
}

/// No snapshot protects anything and no repo has a snapshot ref.
pub fn assert_nothing_left(fx: &Fx) {
    assert_eq!(open_snapshots(fx), []);
    for name in &fx.names {
        assert_eq!(snapshot_refs(fx, name), Vec::<String>::new(), "{name}");
    }
}

/// The only record there is: given up for `reason`, without a manifest.
pub fn assert_given_up(fx: &Fx, reason: ReleaseReason) -> SnapshotId {
    let all = fx.store().snapshots(None, true).unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    let record = &all[0];
    assert_eq!(record.state, SnapshotState::Released, "{record:?}");
    assert_eq!(record.reason, Some(reason));
    assert_eq!(
        record.manifest, None,
        "nobody may see an unverified manifest"
    );
    assert!(record.pins.is_empty(), "{record:?}");
    record.request.id.clone()
}

/// What the daemon does at its start and once an hour: every due snapshot,
/// oldest first.
pub fn sweep(s: &Sessions<'_>) -> Vec<Result<SnapshotRelease>> {
    let now = SystemTime::now();
    let due = s.due_snapshots(now).unwrap();
    due.iter()
        .filter_map(|(id, _)| s.release_if_due(id, now).transpose())
        .collect()
}

/// What a sweep that finished everything released, and why.
pub fn swept(s: &Sessions<'_>) -> Vec<(SnapshotId, ReleaseReason)> {
    let done = sweep(s).into_iter().map(|r| {
        let r = r.unwrap();
        assert_eq!(r.record.state, SnapshotState::Released, "{r:?}");
        (r.record.request.id, r.record.reason.unwrap())
    });
    done.collect()
}

/// Every collector there is, with nothing young enough to be spared. No
/// capture may run beside it: a blob is young until its checkpoint is
/// written, and the age floor, back in place afterwards, is what spares it.
pub fn collect_everything(fx: &Fx) {
    let store = fx.store();
    store.arm(strata_store::Seam::AgeFloor { secs: 0 });
    store.gc(Duration::ZERO).unwrap();
    store.arm(strata_store::Seam::AgeFloor { secs: 3600 });
    for name in &fx.names {
        store.gc_repo(&fx.rn(name), Duration::ZERO).unwrap();
        let main = fx.main(name);
        fx.sb
            .git(&main, &["reflog", "expire", "--expire=now", "--all"]);
        fx.sb.git(&main, &["gc", "--quiet", "--prune=now"]);
    }
}

/// Whether the object database of a main checkout has `object`.
pub fn has_object(fx: &Fx, repo: &str, object: &str) -> bool {
    let mut cmd: Command = fx.sb.cmd(&fx.main(repo));
    cmd.args(["cat-file", "-e", object])
        .stderr(std::process::Stdio::null());
    cmd.status().unwrap().success()
}
