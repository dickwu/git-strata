//! A fork of the session [`super::snap`] makes.
#![allow(dead_code)]

use strata_store::*;
use strata_types::{
    Checkpoint, CheckpointId, CheckpointReason, SessionId, SessionManifest, SnapshotId,
    WorkspaceState,
};

use super::Env;
use super::snap::{checkpoint, name, ready, session, session_id, snap};
use super::world::{added, t};

/// The parent `s-aaaaaaaa` and its ready snapshot `snap-aaaaaaaa`, with one
/// edited file in `app`.
pub fn parent(env: &Env, s: &Store) -> SessionRecord {
    let seen = session(env, s, "aaaaaaaa");
    let cp = checkpoint(s, &seen, b"edited");
    ready(s, "aaaaaaaa", &seen, cp);
    seen
}

/// What `id` needs to be a fork of `snapshot`.
pub fn manifest(env: &Env, s: &Store, snapshot: &SnapshotId, id: &str) -> SessionManifest {
    let record = s.snapshot(snapshot).unwrap().unwrap();
    let id = session_id(id);
    let root = env.root.join("sessions").join(id.as_str());
    let repos = record.manifest.unwrap().repos;
    SessionManifest {
        repos: repos
            .into_iter()
            .map(|(repo, r)| {
                let ws = WorkspaceState {
                    base: r.base,
                    head: r.head,
                    path: root.join(repo.as_str()),
                    tracked: r.tracked,
                };
                (repo, ws)
            })
            .collect(),
        id,
        ticket: Some("try-1".into()),
        agent: None,
        root,
    }
}

pub fn pin(id: &SessionId) -> String {
    format!("refs/strata/pins/{id}")
}

/// Open a fork of `snap-aaaaaaaa` at `t(110)`.
pub fn create(env: &Env, s: &Store, id: &str) -> Result<ForkRecord> {
    let from = snap("aaaaaaaa");
    let m = manifest(env, s, &from, id);
    s.create_fork(&m, &from, &pin(&m.id), t(110), None)
}

/// The state the fork started from, as a checkpoint of its own.
pub fn copy_state(s: &Store, id: &str) -> CheckpointId {
    let record = s.session(&session_id(id)).unwrap().unwrap();
    let blob = s.put_bytes(b"edited").unwrap();
    s.record_checkpoint(Checkpoint {
        id: CheckpointId::try_from(999u64).unwrap(),
        session: record.manifest.id.clone(),
        repo: name("app"),
        base: record.manifest.repos[&name("app")].base.clone(),
        at: t(111),
        reason: CheckpointReason::snapshot(&snap("aaaaaaaa")),
        entries: vec![added("f", &blob)],
    })
    .unwrap()
}

/// A whole fork of `snap-aaaaaaaa`.
pub fn fork(env: &Env, s: &Store, id: &str) -> ForkRecord {
    create(env, s, id).unwrap();
    let cp = copy_state(s, id);
    s.set_fork_checkpoint(&session_id(id), &name("app"), cp)
        .unwrap();
    s.finish_fork(&session_id(id)).unwrap()
}
