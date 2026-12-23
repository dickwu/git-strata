//! Merges of a fork back into its parent (store.md, "Schema v10"): how far
//! each one came, repo by repo.
//!
//! There is no swap of several workspaces at once, so a merge can end with
//! some repos merged and others not. A repo is merged when the move that put
//! its new tree in place is done, or when there was nothing to bring. Both are
//! read from the rows of the moves, and no column claims it a second time.
//!
//! A restore of a whole repo can take a merge back, or return one it took back
//! before. Which restores did is recorded, because no state says it: a file
//! that is as it was before the merge may have been put back on purpose.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{CheckpointId, Code, RepoName, SessionId, SnapshotId, StrataError};

use crate::codec::{from_json, int, ns, opt_time, parse, seq, time, to_json};
use crate::errors::{NOT_WRITTEN, bad_row, err, sql, sql_read, too_large};
use crate::forks::V10;
use crate::rm_state::user_version;
use crate::sql::{Connection, Row, SqlResult, ToSql, params};
use crate::txn::Tx;
use crate::{Result, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeProgress {
    Running,
    /// Every repo is merged.
    Done,
    /// It ended before every repo was merged. The merged ones stay merged.
    Stopped,
}

/// What a merge brings to one repo of the parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeStep {
    /// The fork's checkpoints whose difference it is.
    pub fork_from: CheckpointId,
    pub fork_to: CheckpointId,
    /// The parent's checkpoint it was merged with.
    pub ours: CheckpointId,
    /// Whether the parent's workspace changes at all.
    pub changed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRepo {
    #[serde(flatten)]
    pub step: MergeStep,
    /// The move of the parent's workspace that puts the merge in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// Nothing had to change, or that move is done.
    pub merged: bool,
    /// The checkpoints before the restores that took the merge out of the
    /// workspace and put it back in, in turns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverts: Vec<CheckpointId>,
}

impl MergeRepo {
    /// Whether the parent has the merge: it was made, and no restore of the
    /// repo went back to before it.
    pub fn in_effect(&self) -> bool {
        self.merged && self.reverts.len().is_multiple_of(2)
    }

    /// Whether the parent's checkpoint `at` has the merge, provided that it
    /// was made at all.
    fn is_in(&self, at: CheckpointId) -> bool {
        let earlier = self.reverts.iter().filter(|b| **b < at).count();
        at > self.step.ours && earlier.is_multiple_of(2)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRecord {
    pub id: u64,
    pub parent: SessionId,
    pub fork: SessionId,
    /// The parent as it was before.
    pub snapshot: SnapshotId,
    pub state: MergeProgress,
    #[serde(with = "strata_types::serde_rfc3339")]
    pub started: SystemTime,
    #[serde(skip)]
    pub ended: Option<SystemTime>,
    /// The repos that both sessions track.
    pub repos: BTreeMap<RepoName, MergeRepo>,
}

fn w(op: &'static str) -> impl Fn(crate::sql::Error) -> StrataError + Copy {
    move |e| sql(e, op, NOT_WRITTEN)
}

/// `InvalidInput`, reason `no_such_merge`.
fn no_such_merge(id: u64) -> StrataError {
    err(
        Code::InvalidInput,
        format!("no such merge: {id}"),
        json!({ "reason": "no_such_merge", "merge": id }),
    )
}

// ---------------------------------------------------------------- reads

struct Head {
    id: i64,
    names: (String, String, String),
    state: String,
    times: (i64, Option<i64>),
}

fn head_row(r: &Row) -> SqlResult<Head> {
    Ok(Head {
        id: r.get(0)?,
        names: (r.get(1)?, r.get(2)?, r.get(3)?),
        state: r.get(4)?,
        times: (r.get(5)?, r.get(6)?),
    })
}

fn load_repos(c: &Connection, id: i64) -> Result<BTreeMap<RepoName, MergeRepo>> {
    type Repo = (
        (String, i64, i64, i64, i64),
        (Option<i64>, String, Option<String>),
    );
    let rows: Vec<Repo> = c
        .prepare(
            "SELECT r.repo, r.fork_from, r.fork_to, r.ours, r.changed, r.move_n, r.reverts, \
               (SELECT m.state FROM move_intents m WHERE m.session = r.parent AND m.repo = r.repo AND m.n = r.move_n) \
             FROM merge_repos r WHERE r.merge_id = ?1 ORDER BY r.repo",
        )
        .map_err(sql_read)?
        .query_map([id], |r| {
            Ok((
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
                (r.get(5)?, r.get(6)?, r.get(7)?),
            ))
        })
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    let repos = rows.into_iter();
    let repos = repos.map(|((repo, from, to, ours, changed), (n, reverts, moved))| {
        let reverts: Vec<i64> = from_json(&reverts, "merge_repos.reverts")?;
        let step = MergeStep {
            fork_from: from.into(),
            fork_to: to.into(),
            ours: ours.into(),
            changed: changed == 1,
        };
        let row = MergeRepo {
            step,
            generation: n.map(|n| seq(n, "generation")).transpose()?,
            merged: !step.changed || moved.as_deref() == Some("done"),
            reverts: reverts.into_iter().map(CheckpointId::from).collect(),
        };
        Ok((parse(repo, "repo")?, row))
    });
    repos.collect()
}

fn load(c: &Connection, h: Head) -> Result<MergeRecord> {
    let state = match h.state.as_str() {
        "running" => MergeProgress::Running,
        "done" => MergeProgress::Done,
        "stopped" => MergeProgress::Stopped,
        other => return Err(bad_row(format!("merges.state {other:?}"))),
    };
    let (parent, fork, snapshot) = h.names;
    Ok(MergeRecord {
        id: seq(h.id, "merge")?,
        parent: parse(parent, "session id")?,
        fork: parse(fork, "session id")?,
        snapshot: parse(snapshot, "snapshot id")?,
        state,
        started: time(h.times.0),
        ended: opt_time(h.times.1),
        repos: load_repos(c, h.id)?,
    })
}

/// The merges for which `cond` holds, oldest first. `cond` has one parameter.
fn select(c: &Connection, cond: &str, param: impl ToSql) -> Result<Vec<MergeRecord>> {
    let heads: Vec<Head> = c
        .prepare(&format!(
            "SELECT id, parent, fork, snapshot, state, started_ns, ended_ns FROM merges WHERE {cond} ORDER BY id"
        ))
        .map_err(sql_read)?
        .query_map([param], head_row)
        .map_err(sql_read)?
        .collect::<SqlResult<_>>()
        .map_err(sql_read)?;
    heads.into_iter().map(|h| load(c, h)).collect()
}

fn existing(c: &Connection, id: u64) -> Result<MergeRecord> {
    let mut found = select(c, "id = ?1", int(id, "merge")?)?;
    found.pop().ok_or_else(|| no_such_merge(id))
}

// --------------------------------------------------------------- writes

/// End a running merge. What it came to is read from its moves.
fn end(c: &Connection, op: &'static str, merge: MergeRecord, at: i64) -> Result<MergeRecord> {
    let (state, text) = if merge.repos.values().all(|r| r.merged) {
        (MergeProgress::Done, "done")
    } else {
        (MergeProgress::Stopped, "stopped")
    };
    c.execute(
        "UPDATE merges SET state = ?2, ended_ns = ?3 WHERE id = ?1",
        params![int(merge.id, "merge")?, text, at],
    )
    .map_err(w(op))?;
    Ok(MergeRecord {
        state,
        ended: Some(time(at)),
        ..merge
    })
}

impl Store {
    /// Record a merge that is about to change workspaces of `parent`.
    /// `snapshot` holds the parent as it is now, and `steps` names every repo
    /// that both sessions track.
    ///
    /// The caller holds the queue of `parent`, so a merge into it that is still
    /// marked as running was cut off, and is ended here.
    pub fn begin_merge(
        &self,
        parent: &SessionId,
        fork: &SessionId,
        snapshot: &SnapshotId,
        steps: &BTreeMap<RepoName, MergeStep>,
        at: SystemTime,
    ) -> Result<MergeRecord> {
        const OP: &str = "begin_merge";
        let at = ns(at, "at")?;
        self.write(OP, |c| {
            let running = "state = 'running' AND parent = ?1";
            for left in select(c, running, parent.as_str())? {
                end(c, OP, left, at)?;
            }
            let top: i64 = c
                .query_row("SELECT COALESCE(MAX(id), 0) FROM merges", [], |r| r.get(0))
                .map_err(w(OP))?;
            let id = top.max(0).checked_add(1);
            let id = id.ok_or_else(|| too_large("merge_id"))?;
            c.execute(
                "INSERT INTO merges (id, parent, fork, snapshot, state, started_ns) VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
                params![id, parent.as_str(), fork.as_str(), snapshot.as_str(), at],
            )
            .map_err(w(OP))?;
            for (repo, step) in steps {
                c.execute(
                    "INSERT INTO merge_repos (merge_id, parent, repo, fork_from, fork_to, ours, changed) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        id,
                        parent.as_str(),
                        repo.as_str(),
                        step.fork_from.get(),
                        step.fork_to.get(),
                        step.ours.get(),
                        step.changed
                    ],
                )
                .map_err(w(OP))?;
            }
            Ok(Tx::Commit(existing(c, seq(id, "merge")?)?))
        })
    }

    /// `generation` is the move that puts the merge of `repo` in place. Set
    /// once, before that move swaps anything.
    pub fn set_merge_move(&self, id: u64, repo: &RepoName, generation: u64) -> Result<()> {
        const OP: &str = "set_merge_move";
        let (merge, n) = (int(id, "merge")?, int(generation, "generation")?);
        self.write(OP, |c| {
            let written = c
                .execute(
                    "UPDATE merge_repos SET move_n = ?3 WHERE merge_id = ?1 AND repo = ?2",
                    params![merge, repo.as_str(), n],
                )
                .map_err(w(OP))?;
            if written == 0 {
                return Err(no_such_merge(id));
            }
            Ok(Tx::Commit(()))
        })
    }

    /// The merge ends here: `Done` when every repo is merged, else `Stopped`.
    pub fn end_merge(&self, id: u64, at: SystemTime) -> Result<MergeRecord> {
        const OP: &str = "end_merge";
        let at = ns(at, "at")?;
        self.write(OP, |c| {
            let merge = existing(c, id)?;
            Ok(Tx::Commit(end(c, OP, merge, at)?))
        })
    }

    /// All of `repo` in `session` is about to go back to the checkpoint
    /// `target`; `before` is the one that was just made of it. The merges that
    /// `target` does not have leave the workspace.
    ///
    /// Call it before the first file changes, and [`Store::note_restore_end`]
    /// after the last. A merge that a restore was about to take out or to put
    /// back then counts as taken back when it stops halfway. Bringing it again
    /// changes nothing where it is; the other way round, what is missing would
    /// never come again.
    pub fn note_restore_start(
        &self,
        session: &SessionId,
        repo: &RepoName,
        target: CheckpointId,
        before: CheckpointId,
    ) -> Result<()> {
        let leaves = |r: &MergeRepo| r.is_in(before) && !r.is_in(target);
        self.turn_merges("note_restore_start", session, repo, before, leaves)
    }

    /// All of `repo` in `session` is as in the checkpoint `target` now. The
    /// merges that it has, and `before` did not have, are back.
    pub fn note_restore_end(
        &self,
        session: &SessionId,
        repo: &RepoName,
        target: CheckpointId,
        before: CheckpointId,
    ) -> Result<()> {
        let returns = |r: &MergeRepo| r.is_in(target) && !r.is_in(before);
        self.turn_merges("note_restore_end", session, repo, before, returns)
    }

    /// Every merge into `repo` of `session` for which `turns` is true goes out
    /// of the workspace, or comes back, right after its checkpoint `before`.
    fn turn_merges(
        &self,
        op: &'static str,
        session: &SessionId,
        repo: &RepoName,
        before: CheckpointId,
        turns: impl Fn(&MergeRepo) -> bool,
    ) -> Result<()> {
        self.write(op, |c| {
            for merge in select(c, "parent = ?1", session.as_str())? {
                let Some(row) = merge.repos.get(repo).filter(|r| turns(r)) else {
                    continue;
                };
                let reverts = row.reverts.iter().chain([&before]).map(|b| b.get());
                let reverts = to_json(&reverts.collect::<Vec<_>>(), "merge_repos.reverts")?;
                c.execute(
                    "UPDATE merge_repos SET reverts = ?3 WHERE merge_id = ?1 AND repo = ?2",
                    params![int(merge.id, "merge")?, repo.as_str(), reverts],
                )
                .map_err(w(op))?;
            }
            Ok(Tx::Commit(()))
        })
    }

    /// End every merge that the last daemon did not get to end. Call it at
    /// daemon start, once the open moves are settled.
    pub fn end_cut_off_merges(&self, at: SystemTime) -> Result<Vec<MergeRecord>> {
        const OP: &str = "end_cut_off_merges";
        let at = ns(at, "at")?;
        self.write(OP, |c| {
            let running = select(c, "state = ?1", "running")?.into_iter();
            let ended = running.map(|m| end(c, OP, m, at));
            Ok(Tx::Commit(ended.collect::<Result<_>>()?))
        })
    }

    /// The merges into `parent`, oldest first. The forks may be gone.
    pub fn merges_into(&self, parent: &SessionId) -> Result<Vec<MergeRecord>> {
        self.read(|c| {
            if user_version(c)? < V10 {
                Ok(Vec::new())
            } else {
                select(c, "parent = ?1", parent.as_str())
            }
        })
    }
}
