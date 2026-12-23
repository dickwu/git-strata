//! The way out of an `Unknown` publish row (publish.md §6, D19). A row leaves
//! `Unknown` only on one of two proofs, both read under the repo lock. Nothing
//! is replayed or cleaned up, and a failed read leaves the row as it is.
//!
//! * It landed: a tracking ref holds the row's commit, or the copy a replay
//!   made of it. Only a fetch and a confirmed push write tracking refs.
//! * It did not land: origin's branch was read just now, and neither origin nor
//!   any publish chain holds the commit or a copy. Every push sends
//!   `refs/strata/publish/<branch>`, so a commit is on the chain before it can
//!   be sent. A publish only adds to the chain and a replay copies what was on
//!   it, so the commit either never got there or the human took it off with
//!   `chain --accept-origin`. That works only once origin has left the tip a
//!   push in flight was made against, and a server updates a branch only from
//!   that tip: such a push can no longer land either.
//!
//! The publish of a strict plan has a claim beside its row. The claims are
//! settled first ([`strict::recover`]), which closes the rows they explain, and
//! again after a row was closed here: what proves its outcome ends its claim.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_gitio::{Git, remote_ref};
use strata_store::{PublishPhase, PublishRecord, RefChange, RefOp, RefOutcome, Store};
use strata_types::{Code, CommitOid, PushOutcome, RepoName, SessionId};

use crate::chain::chain_ref;
use crate::pending::Scope;
use crate::push::{REMOTE, outcome_base_for};
use crate::stage;
use crate::strict;
use crate::{Ctx, Result};

/// A branch and the commit one of its refs points at.
pub(crate) type Tip = (String, CommitOid);

/// `outcome.commit` of a row.
fn outcome_commit(r: &PublishRecord) -> Option<CommitOid> {
    let c = r.outcome.as_ref()?.get("commit")?.as_str()?;
    CommitOid::try_from(c.to_owned()).ok()
}

/// The commit the row's records put on the chain.
fn chained(changes: &[RefChange]) -> Option<CommitOid> {
    changes
        .iter()
        .rev()
        .find(|c| c.op == RefOp::UpdateRef && c.outcome == RefOutcome::Applied)
        .map(|c| c.new.clone())
}

/// The commit publish `r` left behind: `outcome.commit`, else what its records
/// put on the chain (a row closed by startup has no outcome). A `Done` row
/// without a commit wrote nothing that counts, whatever its records say: the
/// human dropped that commit.
pub(crate) fn row_commit(store: &Store, r: &PublishRecord) -> Option<CommitOid> {
    if let Some(c) = outcome_commit(r) {
        return Some(c);
    }
    if r.phase != PublishPhase::Unknown {
        return None;
    }
    chained(&store.ref_changes(r.group.id).ok()?)
}

/// How a pass over the `Unknown` rows closed `r`: `Some(true)` when the commit
/// landed, `Some(false)` when it did not. `None`: no pass closed it.
pub(crate) fn proven(r: &PublishRecord) -> Option<bool> {
    let o = r.outcome.as_ref()?;
    let reconciled = r.phase == PublishPhase::Done && o["reconciled"].is_object();
    reconciled.then(|| !o["commit"].is_null())
}

/// §6: a failure that wrote no commit, and whose staging directory could not be
/// removed, stays open until the directory is gone. The directory that keeps
/// `r` open.
pub(crate) fn staging_left(
    store: &Store,
    repo: &RepoName,
    r: &PublishRecord,
) -> Result<Option<PathBuf>> {
    let open = r.phase != PublishPhase::Done;
    let failed = r.outcome.as_ref().is_some_and(|o| o.get("error").is_some());
    if open && failed && row_commit(store, r).is_none() {
        stage::left_behind(store, repo, &r.group)
    } else {
        Ok(None)
    }
}

/// Close the open row `r` with `outcome`; whether this closed it. The publish
/// ended when it stopped, not now: an assignment made since then is not one it
/// can end.
pub(crate) fn close(store: &Store, r: &PublishRecord, outcome: &Value) -> Result<bool> {
    let at = r.ended.unwrap_or_else(SystemTime::now);
    let (from, to) = (PublishPhase::Unknown, PublishPhase::Done);
    store.set_publish_phase(r.group.id, from, to, Some(outcome), at)
}

/// `outcome.stopped` of a publish that left no commit: the code of the error it
/// recorded, if it could record one.
pub(crate) fn stopped_by(outcome: &Value) -> &str {
    let code = outcome["error"]["code"].as_str();
    code.unwrap_or(strict::INTERRUPTED)
}

/// The branch the row's records name: `publish.branch` when it ran.
fn recorded_branch(changes: &[RefChange]) -> Option<&str> {
    let chain = chain_ref("");
    changes.iter().find_map(|c| {
        c.ref_name
            .strip_prefix(chain.as_str())
            .or_else(|| c.ref_name.strip_prefix("refs/heads/"))
    })
}

/// The `Unknown` rows of `repo`.
fn unknown_rows(store: &Store, repo: &RepoName) -> Result<Vec<PublishRecord>> {
    let mut rows = store.open_publishes()?;
    rows.retain(|r| {
        r.phase == PublishPhase::Unknown && r.group.batches.iter().any(|b| b.repo == *repo)
    });
    Ok(rows)
}

/// `tip`'s history holds `c`. An object that is gone is in no history.
fn holds(git: &Git, tip: &CommitOid, c: &CommitOid) -> Result<bool> {
    match git.is_ancestor(c, tip) {
        Err(e) if e.code == Code::NoSuchCommit => Ok(false),
        r => r,
    }
}

/// What one pass read once for all its rows.
struct Refs<'a> {
    store: &'a Store,
    git: &'a Git,
    repo: &'a RepoName,
    /// `publish.branch`: where a row whose records name no branch went.
    branch: &'a str,
    /// Origin's branches read from the remote under this lock.
    fresh: &'a [Tip],
    /// `fresh`, then every other tracking ref.
    origin: Vec<Tip>,
    chains: Vec<Tip>,
}

impl<'a> Refs<'a> {
    fn read(
        store: &'a Store,
        git: &'a Git,
        repo: &'a RepoName,
        branch: &'a str,
        fresh: &'a [Tip],
    ) -> Result<Self> {
        let mut origin = fresh.to_vec();
        for (b, tip) in git.strata_refs_under(&remote_ref(REMOTE, ""))? {
            if !fresh.iter().any(|(f, _)| *f == b) {
                origin.push((b, tip));
            }
        }
        Ok(Refs {
            store,
            git,
            repo,
            branch,
            fresh,
            origin,
            chains: git.strata_refs_under(&chain_ref(""))?,
        })
    }

    /// `c` or its copy, whichever `tip` holds (cheap; `None` is no proof).
    fn carried(
        &self,
        id: u64,
        session: &SessionId,
        c: &CommitOid,
        tip: &CommitOid,
    ) -> Result<Option<CommitOid>> {
        if holds(self.git, tip, c)? {
            return Ok(Some(c.clone()));
        }
        self.git.landed_copy(id, self.repo, session, c, tip)
    }

    /// The outcome of `r`, when it is proven.
    fn judge(&self, r: &PublishRecord) -> Result<Option<Value>> {
        let id = r.group.id;
        let Some(batch) = r.group.batches.iter().find(|b| b.repo == *self.repo) else {
            return Ok(None);
        };
        let session = &batch.session;
        let changes = self.store.ref_changes(id)?;
        let chained = chained(&changes);
        let known = outcome_commit(r).or_else(|| chained.clone());
        let branch = recorded_branch(&changes).unwrap_or(self.branch);
        // The row's own branch first: the outcome names the one that proves it.
        let mut origin: Vec<&Tip> = self.origin.iter().collect();
        origin.sort_by_key(|(b, _)| b != branch);

        if let Some(c) = &known {
            for at in &origin {
                if let Some(found) = self.carried(id, session, c, &at.1)? {
                    return self.landed(r, c, &found, at).map(Some);
                }
            }
            for (_, top) in &self.chains {
                if self.carried(id, session, c, top)?.is_some() {
                    return Ok(None);
                }
            }
        }

        // Not found. Whether it is nowhere needs origin as it is now and the
        // whole history, by the message: a crash can leave a commit on the
        // chain that no record names.
        let Some(at) = self.fresh.iter().find(|(b, _)| b == branch) else {
            return Ok(None);
        };
        let tips: Vec<&CommitOid> = self
            .chains
            .iter()
            .chain(&self.origin)
            .map(|(_, tip)| tip)
            .collect();
        let Some(written) = self.git.publish_commits(id, self.repo, session, &tips)? else {
            return Ok(None);
        };
        for found in &written {
            for at in &origin {
                if holds(self.git, &at.1, found)? {
                    let c = known.as_ref().unwrap_or(found);
                    return self.landed(r, c, found, at).map(Some);
                }
            }
        }
        if !written.is_empty() {
            return Ok(None);
        }
        if staging_left(self.store, self.repo, r)?.is_some() {
            return Ok(None);
        }
        let mut o = self.outcome(r);
        o["stopped"] = match chained {
            Some(_) => json!(strict::DROPPED),
            None => json!(stopped_by(&o)),
        };
        o["commit"] = Value::Null;
        o["reconciled"] = json!({
            "remote": at.1.as_str(),
            "branch": at.0,
            "commit": known.as_ref().map(|c| c.as_str()),
        });
        Ok(Some(o))
    }

    /// [`place_of`] `r`: what `judge` goes by, in the same order.
    fn place(&self, r: &PublishRecord) -> Result<Place> {
        let id = r.group.id;
        let changes = self.store.ref_changes(id)?;
        let nowhere = || Place::Nowhere {
            branch: recorded_branch(&changes).map(str::to_owned),
        };
        let Some(batch) = r.group.batches.iter().find(|b| b.repo == *self.repo) else {
            return Ok(nowhere());
        };
        let session = &batch.session;
        let known = outcome_commit(r).or_else(|| chained(&changes));
        let on = |branch: &String, commit: &CommitOid| Place::Chain {
            branch: branch.clone(),
            commit: commit.clone(),
        };
        if let Some(c) = &known {
            for (_, tip) in &self.origin {
                if self.carried(id, session, c, tip)?.is_some() {
                    return Ok(Place::Origin);
                }
            }
            for (branch, top) in &self.chains {
                if self.carried(id, session, c, top)?.is_some() {
                    return Ok(on(branch, c));
                }
            }
        }
        let tips = self.origin.iter().chain(&self.chains);
        let tips: Vec<&CommitOid> = tips.map(|(_, tip)| tip).collect();
        let Some(written) = self.git.publish_commits(id, self.repo, session, &tips)? else {
            return Ok(Place::Untold);
        };
        for found in &written {
            for (_, tip) in &self.origin {
                if holds(self.git, tip, found)? {
                    return Ok(Place::Origin);
                }
            }
        }
        for found in &written {
            for (branch, top) in &self.chains {
                if holds(self.git, top, found)? {
                    return Ok(on(branch, found));
                }
            }
        }
        if let Some(dir) = staging_left(self.store, self.repo, r)? {
            return Ok(Place::Staging(dir));
        }
        Ok(nowhere())
    }

    fn outcome(&self, r: &PublishRecord) -> Value {
        r.outcome
            .clone()
            .filter(Value::is_object)
            .unwrap_or_else(|| outcome_base_for(self.repo))
    }

    /// The row's commit `c` landed as `found`, which `at` holds.
    fn landed(
        &self,
        r: &PublishRecord,
        c: &CommitOid,
        found: &CommitOid,
        at: &Tip,
    ) -> Result<Value> {
        let mut o = self.outcome(r);
        o["commit"] = json!(c.as_str());
        o["push"] = serde_json::to_value(PushOutcome::Pushed).unwrap_or(Value::Null);
        o["reconciled"] = json!({ "remote": at.1.as_str(), "branch": at.0 });
        if found != c {
            o["reconciled"]["copy"] = json!(found.as_str());
        }
        // The files end their assignment and answer a re-run, as those of a
        // publish that finished do.
        if !o["paths"].is_array() {
            let paths = match self.git.commit_paths(c) {
                Err(e) if e.code == Code::NoSuchCommit => self.git.commit_paths(found)?,
                r => r?,
            };
            o["paths"] = json!(paths);
        }
        Ok(o)
    }

    /// Close `r` when its outcome is proven; whether this closed it.
    fn settle_row(&self, r: &PublishRecord) -> Result<bool> {
        let Some(o) = self.judge(r)? else {
            return Ok(false);
        };
        if !close(self.store, r, &o)? {
            return Ok(false);
        }
        let (stopped, proof) = (o["stopped"].as_str(), &o["reconciled"]);
        tracing::info!(publish = r.group.id, stopped, %proof, "unknown publish settled");
        Ok(true)
    }
}

/// Where the commit of an open publish is, by the local refs alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// On origin as last fetched, itself or as the copy a replay made of it:
    /// the next look settles the row.
    Origin,
    /// Only on the publish chain of `branch`: the row stays until origin has it
    /// too, or the human takes it off the chain.
    Chain { branch: String, commit: CommitOid },
    /// On neither: the next publish settles the row, as it reads origin first,
    /// `branch` included: the one the records name, if they name any. While
    /// origin has no such branch, nothing is proven and the row stays.
    Nowhere { branch: Option<String> },
    /// The same, but the publish could not remove this staging directory, and
    /// the row stays until that is gone.
    Staging(PathBuf),
    /// Not found, which proves nothing: the history is shallow.
    Untold,
}

/// What [`reconcile_unknown_at`] has to go by for `r`, an open publish of
/// `repo`, for a caller that only looks: it takes no lock, fetches nothing and
/// writes nothing. A `Running` row is read like the `Unknown` one a start of the
/// daemon turns it into. The commit of a closed row that is `Nowhere` was taken
/// off the chain by the human.
pub fn place_of(store: &Store, git: &Git, repo: &RepoName, r: &PublishRecord) -> Result<Place> {
    // The branch only matters for what was read from origin just now.
    Refs::read(store, git, repo, "", &[])?.place(r)
}

/// Settle the claims of strict plans in `repo`, and close every `Unknown` row
/// whose outcome is proven; the ids closed.
fn settle(
    store: &Store,
    git: &Git,
    repo: &RepoName,
    branch: &str,
    fresh: &[Tip],
) -> Result<Vec<u64>> {
    let scope = Scope {
        store,
        git,
        repo,
        branch,
    };
    // The claims know more than the rows: how far a run got, and what plan it
    // was for.
    let mut ids = strict::recover(scope);
    let rows = unknown_rows(store, repo)?;
    if rows.is_empty() {
        return Ok(ids);
    }
    let refs = Refs::read(store, git, repo, branch, fresh)?;
    let by_claim = ids.len();
    for r in &rows {
        let id = r.group.id;
        match refs.settle_row(r) {
            Ok(true) => ids.push(id),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(publish = id, error = %e.message, "unknown publish not reconciled");
            }
        }
    }
    if ids.len() > by_claim {
        ids.extend(strict::recover(scope));
    }
    Ok(ids)
}

/// [`settle`], for a caller that goes on without it. `branch` is
/// `publish.branch`, and `fresh` what was read from origin just now, under the
/// repo's write lock that the caller holds.
pub(crate) fn settle_or_warn(
    store: &Store,
    git: &Git,
    repo: &RepoName,
    branch: &str,
    fresh: &[Tip],
) -> Vec<u64> {
    settle(store, git, repo, branch, fresh).unwrap_or_else(|e| {
        tracing::warn!(%repo, error = %e.message, "unknown publishes not reconciled");
        Vec::new()
    })
}

/// Close the `Unknown` publish rows of `repo` whose outcome is proven, given
/// `tip`: origin's `branch` (`publish.branch`) as a fetch or a confirmed push
/// just read it. The claims of strict plans are settled along with them.
/// Returns the ids closed. The caller holds `repo`'s write lock.
pub fn reconcile_unknown_at(
    store: &Store,
    git: &Git,
    repo: &RepoName,
    branch: &str,
    tip: &CommitOid,
) -> Vec<u64> {
    settle_or_warn(
        store,
        git,
        repo,
        branch,
        &[(branch.to_owned(), tip.clone())],
    )
}

/// [`reconcile_unknown_at`] from local refs alone, so an offline remote never
/// blocks it. The tracking refs are as old as the last fetch: they can show
/// that a commit landed, never that it did not. The caller holds `repo`'s write
/// lock, or is starting up.
pub fn reconcile_unknown_from_tracking(
    store: &Store,
    git: &Git,
    repo: &RepoName,
    branch: &str,
) -> Vec<u64> {
    settle_or_warn(store, git, repo, branch, &[])
}

/// Before the §6 check of a publish: read origin under the repo lock, today's
/// branch and those the open rows went to, and close what that proves. A branch
/// that cannot be fetched leaves its rows as they are.
pub(crate) fn before_publish(ctx: &Ctx) {
    if let Err(e) = settle_from_origin(ctx) {
        tracing::warn!(repo = %ctx.repo, error = %e.message, "unknown publishes not reconciled");
    }
}

fn settle_from_origin(ctx: &Ctx) -> Result<()> {
    let rows = unknown_rows(ctx.store, ctx.repo)?;
    if rows.is_empty() {
        return Ok(());
    }
    let today = &ctx.cfg.publish.branch;
    let mut branches = BTreeSet::from([today.clone()]);
    for r in &rows {
        let changes = ctx.store.ref_changes(r.group.id)?;
        branches.extend(recorded_branch(&changes).map(str::to_owned));
    }
    ctx.locks.with_repo(ctx.repo, &mut || {
        let mut fresh = Vec::new();
        for b in &branches {
            let fetched = ctx.git.fetch(REMOTE, b);
            if *b == ctx.cfg.default_branch {
                let error = fetched.as_ref().err().map(|e| e.message.as_str());
                let _ = ctx.store.record_fetch(
                    ctx.repo,
                    fetched.is_ok(),
                    error,
                    SystemTime::now(),
                );
            }
            match fetched {
                Ok(tip) => fresh.push((b.clone(), tip)),
                Err(e) => {
                    tracing::warn!(repo = %ctx.repo, branch = %b, error = %e.message, "origin not read; its unknown publishes stay");
                }
            }
        }
        settle(ctx.store, ctx.git, ctx.repo, today, &fresh).map(|_| ())
    })?
}
