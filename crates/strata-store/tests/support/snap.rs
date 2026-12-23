//! A session with a tracked `app` and an untracked `lib`, and what a caller
//! needs to take snapshots of it.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use strata_store::*;
use strata_types::{
    BaseGen, BaseManifest, CheckpointId, CheckpointReason, CommitOid, DepsFacts, DepsSet,
    DepsSetId, RepoName, SessionId, SessionManifest, SnapshotCapture, SnapshotDeps, SnapshotId,
    SnapshotRepo, TreeOid, Uncaptured, UncapturedKind, WorkspaceState,
};

use super::Env;
use super::world::{added, rp, t};

pub const K0: Duration = Duration::ZERO;

pub fn name(s: &str) -> RepoName {
    RepoName::try_from(s.to_string()).unwrap()
}
pub fn oid(c: char) -> CommitOid {
    CommitOid::try_from(c.to_string().repeat(40)).unwrap()
}
pub fn deps_id(c: char) -> DepsSetId {
    DepsSetId::try_from(c.to_string().repeat(64)).unwrap()
}
pub fn base(repo: &str, tree: char) -> BaseGen {
    BaseGen {
        repo: name(repo),
        tree: TreeOid::try_from(tree.to_string().repeat(40)).unwrap(),
        deps: deps_id('a'),
    }
}
pub fn session_id(s: &str) -> SessionId {
    SessionId::try_from(format!("s-{s}")).unwrap()
}
pub fn snap(s: &str) -> SnapshotId {
    SnapshotId::try_from(format!("snap-{s}")).unwrap()
}

/// Register `g` at `t(at)` with its deps set and a directory of one file.
pub fn register(s: &Store, g: &BaseGen, at: u64) {
    let set = DepsSet {
        id: g.deps.clone(),
        repo: g.repo.clone(),
        inputs_hash: "0".repeat(64),
        platform: "darwin-arm64".into(),
        toolchain: "bun@1.1.0".into(),
        dirs: vec![],
    };
    if s.deps_set(&g.repo, &g.deps).unwrap().is_none() {
        s.record_deps_set(&set, DepsOrigin::Empty, None, t(1))
            .unwrap();
    }
    let m = BaseManifest {
        tree: g.tree.clone(),
        entries: BTreeMap::new(),
    };
    s.record_base_gen(g, &m, t(at)).unwrap();
    fs::create_dir_all(s.base_dir(g)).unwrap();
    fs::write(s.base_dir(g).join("f"), b"hello").unwrap();
}

/// An active session on tree `1` of both repos, with `app` tracked and `lib`
/// not. Each head is a commit of its own, which no tree says.
pub fn session(env: &Env, s: &Store, id: &str) -> SessionRecord {
    for repo in ["app", "lib"] {
        if !s.has_base_gen(&base(repo, '1')).unwrap() {
            register(s, &base(repo, '1'), 1);
        }
    }
    let id = session_id(id);
    let root = env.root.join("sessions").join(id.as_str());
    let ws = |repo: &str, head, tracked| WorkspaceState {
        base: base(repo, '1'),
        head: oid(head),
        path: root.join(repo),
        tracked,
    };
    let repos = BTreeMap::from([
        (name("app"), ws("app", 'c', true)),
        (name("lib"), ws("lib", 'd', false)),
    ]);
    let manifest = SessionManifest {
        id: id.clone(),
        ticket: None,
        agent: None,
        root,
        repos,
    };
    s.create_session(&manifest, t(10)).unwrap();
    advance(s, &id, Lifecycle::Creating, Lifecycle::Active);
    s.session(&id).unwrap().unwrap()
}

pub fn advance(s: &Store, id: &SessionId, from: Lifecycle, to: Lifecycle) {
    let scene = (to == Lifecycle::Unknown).then(|| serde_json::json!({ "why": "test" }));
    assert!(
        s.set_lifecycle(id, from, to, scene.as_ref(), t(12))
            .unwrap()
    );
}

pub fn remove(s: &Store, id: &SessionId) {
    advance(s, id, Lifecycle::Active, Lifecycle::Removing);
    advance(s, id, Lifecycle::Removing, Lifecycle::Removed);
}

/// Move `repo` onto a registered base, as `sync` and `rebase` do.
pub fn move_to(s: &Store, seen: &SessionRecord, g: &BaseGen, head: char) -> u64 {
    let (id, staging) = (&seen.manifest.id, seen.manifest.root.join("stage"));
    let n = s
        .begin_move(id, &g.repo, g, &oid(head), &staging, t(20))
        .unwrap();
    assert!(
        s.set_move_state(
            id,
            &g.repo,
            n,
            MoveState::Preparing,
            MoveState::Swapping,
            Some(&[]),
            t(21)
        )
        .unwrap()
    );
    s.finish_move(id, &g.repo, n, &[], t(22)).unwrap();
    n
}

/// An explicit checkpoint of `app` on the base it has now, one file with
/// `bytes`.
pub fn checkpoint(s: &Store, seen: &SessionRecord, bytes: &[u8]) -> CheckpointId {
    try_checkpoint(s, seen, bytes).unwrap()
}

/// [`checkpoint`] beside a gc that has no age floor: `Err` when it took the
/// blob before the row that names it was written.
pub fn try_checkpoint(s: &Store, seen: &SessionRecord, bytes: &[u8]) -> Result<CheckpointId> {
    let blob = s.put_bytes(bytes).unwrap();
    s.record_checkpoint(strata_types::Checkpoint {
        id: CheckpointId::try_from(999u64).unwrap(),
        session: seen.manifest.id.clone(),
        repo: name("app"),
        base: seen.manifest.repos[&name("app")].base.clone(),
        at: t(50),
        reason: CheckpointReason::Manual {
            message: "snapshot".into(),
        },
        entries: vec![added("f", &blob)],
    })
}

pub fn request(id: &str, seen: &SessionRecord) -> SnapshotRequest {
    SnapshotRequest {
        id: snap(id),
        session: seen.manifest.id.clone(),
        strict: false,
        note: Some("before the refactor".into()),
        created: t(100),
        expires: t(200),
    }
}

pub fn capture() -> SnapshotCapture {
    SnapshotCapture {
        started: t(101),
        verified: t(103),
        attempts: 2,
    }
}

/// What a capture of `seen` found: `app` at checkpoint `cp`, and a dirty
/// `lib` whose dependency inputs changed since its set was sealed.
pub fn repos(seen: &SessionRecord, cp: CheckpointId) -> BTreeMap<RepoName, SnapshotRepo> {
    let facts = |inputs: char| DepsFacts {
        set: None,
        inputs_hash: inputs.to_string().repeat(64),
        platform: "darwin-arm64".into(),
        toolchain: Some("bun@1.1.0".into()),
    };
    seen.manifest
        .repos
        .iter()
        .map(|(repo, ws)| {
            let dirty = Uncaptured::of(UncapturedKind::UntrackedChanges, vec![rp("edited.txt")]);
            let row = SnapshotRepo {
                tracked: ws.tracked,
                generation: seen.workspaces[repo].generation,
                head: ws.head.clone(),
                base: ws.base.clone(),
                checkpoint: ws.tracked.then_some(cp),
                uncaptured: if ws.tracked {
                    vec![]
                } else {
                    dirty.into_iter().collect()
                },
                deps: SnapshotDeps {
                    sealed: DepsFacts {
                        set: Some(ws.base.deps.clone()),
                        ..facts('0')
                    },
                    found: facts(if ws.tracked { '0' } else { '7' }),
                },
            };
            (repo.clone(), row)
        })
        .collect()
}

/// A verified snapshot of `seen` with `app` at checkpoint `cp`.
pub fn ready(s: &Store, id: &str, seen: &SessionRecord, cp: CheckpointId) -> SnapshotRecord {
    s.begin_snapshot(&request(id, seen), seen).unwrap();
    s.finish_snapshot(&snap(id), seen, &capture(), &repos(seen, cp))
        .unwrap()
}

/// Both steps of a release, at `t(at)`.
pub fn release(s: &Store, id: &str, reason: ReleaseReason, at: u64) -> SnapshotRecord {
    s.begin_release(&snap(id), reason).unwrap();
    s.finish_release(&snap(id), t(at)).unwrap()
}
