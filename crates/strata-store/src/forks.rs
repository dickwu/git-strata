//! Forks (store.md, "Schema v10"): the sessions made from a snapshot, and
//! where each of their repos started.
//!
//! A fork outlives what it was made from. Its parent and its snapshot are
//! names that may point at nothing later, and everything it needs is its own:
//! the workspace rows keep the base generations, the pin refs keep the
//! commits, and each tracked repo has a checkpoint of the state it started
//! from. The snapshot is held until those exist, and no longer.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{
    BaseGen, CheckpointId, Code, CommitOid, RepoName, SessionId, SessionManifest, Snapshot,
    SnapshotId, SnapshotRepo, StrataError,
};

use crate::codec::{int, lifecycle_of, ns, parse, seq, time};
use crate::errors::{NOT_WRITTEN, bad_row, err, sql, sql_read};
use crate::rm_state::user_version;
use crate::sql::{Connection, OptionalExtension, Row, SqlResult, params};
use crate::txn::Tx;
use crate::{DevPortsPolicy, Lifecycle, PendingSource, RebasePending, Result, Store};

/// The schema version that has the fork tables.
pub(crate) const V10: i64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkState {
    /// Its workspaces are being built, and its snapshot is held. One whose
    /// session is no longer `Creating` failed, and never becomes `Ready`.
    Creating,
    /// It was built, with a checkpoint of the state it started from in every
    /// tracked repo.
    Ready,
}

/// Where one repo of a fork started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkRepo {
    pub tracked: bool,
    pub head: CommitOid,
    pub base: BaseGen,
    /// The parent's workspace generation the snapshot captured.
    pub parent_generation: u64,
    /// The snapshot's checkpoint, in the parent's numbering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_checkpoint: Option<CheckpointId>,
    /// The ref that keeps `head` for the fork.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The fork's own checkpoint of the same state. `None` while it is being
    /// created, and always for an untracked repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointId>,
}

/// A session made from a snapshot of another one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkRecord {
    pub session: SessionId,
    pub parent: SessionId,
    pub snapshot: SnapshotId,
    pub state: ForkState,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub created: SystemTime,
    pub repos: BTreeMap<RepoName, ForkRepo>,
}

impl ForkRecord {
    /// `InvalidInput`, reason `fork_candidate`: `why` says what a fork is not
    /// for. A fork holds work of its parent that the parent never published.
    pub fn refusal(&self, why: &str) -> StrataError {
        let (id, parent) = (&self.session, &self.parent);
        err(
            Code::InvalidInput,
            format!("session {id} is a fork of session {parent}: {why}"),
            json!({ "reason": "fork_candidate", "session": id, "parent": parent, "snapshot": self.snapshot }),
        )
    }
}

/// The sessions that keep the base they have, because the forks of one
/// snapshot are compared on it and merged back on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FixedBases {
    forks: BTreeSet<SessionId>,
    parents: BTreeSet<SessionId>,
}

impl FixedBases {
    /// `session` was made from a snapshot of another one and is not removed.
    pub fn is_fork(&self, session: &SessionId) -> bool {
        self.forks.contains(session)
    }

    /// Nothing automatic may move `session` to another base: it is a fork, or
    /// one that was made from it can still be merged into it.
    pub fn is_fixed(&self, session: &SessionId) -> bool {
        self.is_fork(session) || self.parents.contains(session)
    }

    /// `row` is a move to a newer main, which waits until no fork can be merged
    /// into its session any more. Nothing is wrong, and nobody has to act.
    pub fn holds(&self, row: &RebasePending) -> bool {
        row.source == PendingSource::Main && self.is_fixed(&row.session)
    }
}

fn w(op: &'static str) -> impl Fn(crate::sql::Error) -> StrataError + Copy {
    move |e| sql(e, op, NOT_WRITTEN)
}

/// `InvalidInput`, reason `not_a_fork`.
pub fn not_a_fork(session: &SessionId) -> StrataError {
    err(
        Code::InvalidInput,
        format!("session {session} was not forked from a snapshot"),
        json!({ "reason": "not_a_fork", "session": session }),
    )
}

// ---------------------------------------------------------------- reads

struct Head {
    session: String,
    parent: String,
    snapshot: String,
    state: String,
    created: i64,
}

const HEAD_SQL: &str = "SELECT session, parent, snapshot, state, created_ns FROM forks";

fn head_row(r: &Row) -> SqlResult<Head> {
    Ok(Head {
        session: r.get(0)?,
        parent: r.get(1)?,
        snapshot: r.get(2)?,
        state: r.get(3)?,
        created: r.get(4)?,
    })
}

fn load_repos(c: &Connection, session: &str) -> Result<BTreeMap<RepoName, ForkRepo>> {
    type Repo = (
        (String, i64, String, String, String),
        (i64, Option<i64>, String, Option<i64>),
    );
    let rows: Vec<Repo> = c
        .prepare(
            "SELECT repo, tracked, head, base_tree, base_deps, parent_generation, parent_checkpoint, ref_name, checkpoint \
             FROM fork_repos WHERE session = ?1 ORDER BY repo",
        )
        .map_err(sql_read)?
        .query_map([session], |r| {
            Ok((
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
                (r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?),
            ))
        })
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    rows.into_iter()
        .map(
            |(
                (repo, tracked, head, tree, deps),
                (generation, parent_checkpoint, ref_name, checkpoint),
            )| {
                let repo: RepoName = parse(repo, "repo")?;
                let row = ForkRepo {
                    tracked: tracked == 1,
                    head: parse(head, "commit")?,
                    base: BaseGen {
                        repo: repo.clone(),
                        tree: parse(tree, "tree")?,
                        deps: parse(deps, "deps set id")?,
                    },
                    parent_generation: seq(generation, "generation")?,
                    parent_checkpoint: parent_checkpoint.map(CheckpointId::from),
                    ref_name,
                    checkpoint: checkpoint.map(CheckpointId::from),
                };
                Ok((repo, row))
            },
        )
        .collect()
}

fn load(c: &Connection, h: Head) -> Result<ForkRecord> {
    let state = match h.state.as_str() {
        "creating" => ForkState::Creating,
        "ready" => ForkState::Ready,
        other => return Err(bad_row(format!("forks.state {other:?}"))),
    };
    Ok(ForkRecord {
        repos: load_repos(c, &h.session)?,
        session: parse(h.session, "session id")?,
        parent: parse(h.parent, "session id")?,
        snapshot: parse(h.snapshot, "snapshot id")?,
        state,
        created: time(h.created),
    })
}

fn find(c: &Connection, session: &SessionId) -> Result<Option<ForkRecord>> {
    c.query_row(
        &format!("{HEAD_SQL} WHERE session = ?1"),
        [session.as_str()],
        head_row,
    )
    .optional()
    .map_err(sql_read)?
    .map(|h| load(c, h))
    .transpose()
}

fn existing(c: &Connection, session: &SessionId) -> Result<ForkRecord> {
    find(c, session)?.ok_or_else(|| not_a_fork(session))
}

/// The forks still being built from snapshot `id` (none before schema v10).
/// They read its checkpoints and rely on its refs until they are ready.
pub(crate) fn being_built(c: &Connection, id: &SnapshotId) -> Result<Vec<SessionId>> {
    if user_version(c)? < V10 {
        return Ok(Vec::new());
    }
    let sessions: Vec<String> = c
        .prepare(
            "SELECT f.session FROM forks f JOIN sessions s ON s.id = f.session \
             WHERE f.snapshot = ?1 AND f.state = 'creating' AND s.lifecycle = 'creating' ORDER BY f.session",
        )
        .map_err(sql_read)?
        .query_map([id.as_str()], |r| r.get(0))
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    sessions
        .into_iter()
        .map(|s| parse(s, "session id"))
        .collect()
}

/// Which sessions keep their base. A fork does until it is removed. A parent
/// does for a fork that can still be merged: one that is being made or in use,
/// while the parent stands on the tree and the commit they share in every repo.
fn fixed(c: &Connection) -> Result<FixedBases> {
    if user_version(c)? < V10 {
        return Ok(FixedBases::default());
    }
    let left: BTreeSet<String> = c
        .prepare(
            "SELECT DISTINCT f.session FROM forks f JOIN fork_repos r ON r.session = f.session \
             LEFT JOIN workspaces w ON w.session = f.parent AND w.repo = r.repo AND w.tracked = 1 \
             LEFT JOIN base_gens g ON g.repo = w.repo AND g.id = w.base_gen \
             WHERE r.tracked = 1 AND (w.head IS NOT r.head OR g.tree IS NOT r.base_tree)",
        )
        .map_err(sql_read)?
        .query_map([], |r| r.get(0))
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    let rows: Vec<(String, String, String)> = c
        .prepare(
            "SELECT f.session, f.parent, s.lifecycle FROM forks f JOIN sessions s ON s.id = f.session \
             WHERE s.lifecycle <> 'removed'",
        )
        .map_err(sql_read)?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    let mut out = FixedBases::default();
    for (session, parent, lifecycle) in rows {
        let used = matches!(
            lifecycle_of(&lifecycle)?,
            Lifecycle::Creating | Lifecycle::Active
        );
        if used && !left.contains(&session) {
            out.parents.insert(parse(parent, "session id")?);
        }
        out.forks.insert(parse(session, "session id")?);
    }
    Ok(out)
}

/// `Busy`, reason `held_by_forks`, for a move to a newer main that is about to
/// replace a workspace. It may have begun before the fork was made, and is
/// refused in the commit that would let it go on. A move that keeps the tree
/// and the commit, such as that of a merge, goes on, and so does one that
/// somebody asked for, or one to another commit than the row that waits for
/// main: that is the session's own publish.
pub(crate) fn refuse_held_move(
    c: &Connection,
    session: &str,
    repo: &str,
    generation: i64,
) -> Result<()> {
    if user_version(c)? < V10 {
        return Ok(());
    }
    let leaves: Option<i64> = c
        .query_row(
            "SELECT m.n FROM move_intents m \
             JOIN move_activity a ON a.session = m.session AND a.repo = m.repo AND a.n = m.n \
             JOIN rebase_pending p ON p.session = m.session AND p.repo = m.repo \
             JOIN workspaces w ON w.session = m.session AND w.repo = m.repo \
             JOIN base_gens g ON g.repo = w.repo AND g.id = w.base_gen \
             WHERE m.session = ?1 AND m.repo = ?2 AND m.n = ?3 AND a.policy = 'auto' AND p.source = 'main' \
               AND p.head = m.head AND (m.to_tree <> g.tree OR m.head <> w.head)",
            params![session, repo, generation],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_read)?;
    if leaves.is_none() || !fixed(c)?.is_fixed(&parse(session.to_owned(), "session id")?) {
        return Ok(());
    }
    Err(err(
        Code::Busy,
        format!(
            "{repo} of session {session} keeps its base while a fork can be merged into the session"
        ),
        json!({ "reason": "held_by_forks", "session": session, "repo": repo }),
    ))
}

// --------------------------------------------------------------- writes

/// The workspaces are the snapshot's repos, each where the snapshot has it.
fn starts_from(manifest: &SessionManifest, snapshot: &Snapshot) -> bool {
    manifest.repos.keys().eq(snapshot.repos.keys())
        && manifest.repos.iter().all(|(repo, ws)| {
            let from = &snapshot.repos[repo];
            (ws.tracked, &ws.head, &ws.base) == (from.tracked, &from.head, &from.base)
        })
}

fn insert_repo(
    c: &Connection,
    session: &SessionId,
    repo: &RepoName,
    from: &SnapshotRepo,
    ref_name: &str,
) -> Result<()> {
    const OP: &str = "create_fork";
    c.execute(
        "INSERT INTO fork_repos (session, repo, tracked, head, base_tree, base_deps, parent_generation, parent_checkpoint, ref_name) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            session.as_str(),
            repo.as_str(),
            from.tracked,
            from.head.as_str(),
            from.base.tree.as_str(),
            from.base.deps.as_str(),
            int(from.generation, "generation")?,
            from.checkpoint.map(CheckpointId::get),
            ref_name
        ],
    )
    .map_err(w(OP))?;
    Ok(())
}

impl Store {
    /// The rows of a new fork, in the commit that creates its session. Only
    /// a snapshot work may start from is taken ([`SnapshotRecord::startable`]),
    /// and from this commit on it is held until the fork is ready or failed.
    ///
    /// [`SnapshotRecord::startable`]: crate::SnapshotRecord::startable
    pub fn create_fork(
        &self,
        manifest: &SessionManifest,
        snapshot: &SnapshotId,
        ref_name: &str,
        at: SystemTime,
        policy: Option<&DevPortsPolicy>,
    ) -> Result<ForkRecord> {
        const OP: &str = "create_fork";
        let (id, created) = (&manifest.id, ns(at, "at")?);
        self.create_session_and(manifest, at, policy, |c| {
            let record = crate::snapshots::existing(c, snapshot)?;
            let from = record.startable(at)?;
            if !starts_from(manifest, from) {
                return Err(err(
                    Code::InvalidInput,
                    format!("the workspaces of {id} are not those of snapshot {snapshot}"),
                    json!({ "reason": "fork_manifest", "session": id, "snapshot": snapshot }),
                ));
            }
            c.execute(
                "INSERT INTO forks (session, parent, snapshot, state, created_ns) VALUES (?1, ?2, ?3, 'creating', ?4)",
                params![id.as_str(), from.session.as_str(), snapshot.as_str(), created],
            )
            .map_err(w(OP))?;
            for (repo, r) in &from.repos {
                insert_repo(c, id, repo, r, ref_name)?;
            }
            existing(c, id)
        })
    }

    /// Record the fork's own checkpoint of the state `repo` started from.
    /// Written once, while the fork is being created.
    pub fn set_fork_checkpoint(
        &self,
        session: &SessionId,
        repo: &RepoName,
        checkpoint: CheckpointId,
    ) -> Result<()> {
        const OP: &str = "set_fork_checkpoint";
        self.write(OP, |c| {
            let n = c
                .execute(
                    "UPDATE fork_repos SET checkpoint = ?3 WHERE session = ?1 AND repo = ?2",
                    params![session.as_str(), repo.as_str(), checkpoint.get()],
                )
                .map_err(w(OP))?;
            if n == 0 {
                return Err(not_a_fork(session));
            }
            Ok(Tx::Commit(()))
        })
    }

    /// The fork is whole: it is `Ready` and its session `Active` in one
    /// commit, so no reader finds one without the other.
    pub fn finish_fork(&self, session: &SessionId) -> Result<ForkRecord> {
        const OP: &str = "finish_fork";
        self.write(OP, |c| {
            let id = session.as_str();
            let n = c
                .execute("UPDATE forks SET state = 'ready' WHERE session = ?1", [id])
                .map_err(w(OP))?;
            if n == 0 {
                return Err(not_a_fork(session));
            }
            c.execute(
                "UPDATE sessions SET lifecycle = 'active' WHERE id = ?1",
                [id],
            )
            .map_err(w(OP))?;
            Ok(Tx::Commit(existing(c, session)?))
        })
    }

    /// Where `session` was forked from. `None` for every other session.
    pub fn fork_of(&self, session: &SessionId) -> Result<Option<ForkRecord>> {
        self.read(|c| {
            if user_version(c)? < V10 {
                Ok(None)
            } else {
                find(c, session)
            }
        })
    }

    /// Refuse what a fork is not for. `Ok` for every other session.
    pub fn refuse_fork(&self, session: &SessionId, why: &str) -> Result<()> {
        match self.fork_of(session)? {
            Some(fork) => Err(fork.refusal(why)),
            None => Ok(()),
        }
    }

    /// The forks of `parent`, oldest first, for as long as gc keeps their
    /// sessions. The parent itself may be gone.
    pub fn forks_of(&self, parent: &SessionId) -> Result<Vec<ForkRecord>> {
        self.read(|c| {
            if user_version(c)? < V10 {
                return Ok(Vec::new());
            }
            let heads: Vec<Head> = c
                .prepare(&format!(
                    "{HEAD_SQL} WHERE parent = ?1 ORDER BY created_ns, session"
                ))
                .map_err(sql_read)?
                .query_map([parent.as_str()], head_row)
                .map_err(sql_read)?
                .collect::<SqlResult<_>>()
                .map_err(sql_read)?;
            heads.into_iter().map(|h| load(c, h)).collect()
        })
    }

    /// Which sessions keep their base. A fork that was cut off while it was
    /// being created keeps its own, and no longer that of its parent.
    pub fn fixed_bases(&self) -> Result<FixedBases> {
        self.read(fixed)
    }
}
