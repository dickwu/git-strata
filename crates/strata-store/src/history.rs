//! Read-only checkpoint history of one session, named by its exact id
//! (store.md "Session history"): open, closed, or moved to an archive shard.
//!
//! Choosing a session to work on leaves closed ones out. This lookup finds
//! them, and only reads: nothing here changes a lifecycle or brings a session
//! back.

use std::collections::BTreeSet;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{Checkpoint, CheckpointId, Code, RepoName, RepoPath, SessionId, StrataError};

use crate::archive::shard_of;
use crate::checkpoints::{HEADS, WITH_BASE, checkpoint_on, head_of, info};
use crate::codec::{int, time};
use crate::cursor::CursorScope;
use crate::errors::{corrupt, err, sql_read};
use crate::open::read_txn;
use crate::sessions::load_session_by_id;
use crate::sql::{Connection, OptionalExtension, params};
use crate::{CheckpointInfo, Lifecycle, Result, SessionRecord, Store, overlay_refs};

/// Where a session's history is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryState {
    /// Not removed.
    Open,
    /// Removed. Its rows, and the bases and blobs they pin, are still in the
    /// store until the store-wide gc deletes them.
    Closed,
    /// Removed, and its rows moved to an archive shard at `at`. A shard pins
    /// nothing: gc may already have taken the bases and blobs.
    Archived { at: SystemTime },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistorySession {
    pub record: SessionRecord,
    pub state: HistoryState,
}

/// The kind of a `CheckpointReason`, to filter on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonKind {
    ToolCall,
    Manual,
    BeforePublish,
    BeforeRestore,
    BeforeRollout,
    BeforeRemove,
}

impl ReasonKind {
    pub const ALL: [ReasonKind; 6] = [
        ReasonKind::ToolCall,
        ReasonKind::Manual,
        ReasonKind::BeforePublish,
        ReasonKind::BeforeRestore,
        ReasonKind::BeforeRollout,
        ReasonKind::BeforeRemove,
    ];

    /// Its name in the `reason` column and on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasonKind::ToolCall => "tool_call",
            ReasonKind::Manual => "manual",
            ReasonKind::BeforePublish => "before_publish",
            ReasonKind::BeforeRestore => "before_restore",
            ReasonKind::BeforeRollout => "before_rollout",
            ReasonKind::BeforeRemove => "before_remove",
        }
    }
}

/// Which checkpoints a listing shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryFilter {
    pub repo: Option<RepoName>,
    /// Any of these; empty: every reason.
    pub reasons: BTreeSet<ReasonKind>,
    /// Those that record a change against their base at this path or under it.
    pub path: Option<RepoPath>,
}

impl HistoryFilter {
    fn scope(&self, id: &SessionId) -> CursorScope {
        CursorScope::new(&json!([
            "checkpoints",
            id,
            self.repo,
            self.reasons,
            self.path,
            "id desc"
        ]))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPage {
    pub session: HistorySession,
    /// Newest first.
    pub checkpoints: Vec<CheckpointInfo>,
    /// The cursor of the next page; `None` on the last one.
    pub next: Option<String>,
}

enum Found<T> {
    Store(SessionRecord, T),
    Shard {
        shard_id: String,
        rel_path: String,
        archived: i64,
    },
    Nowhere,
}

impl Store {
    /// At most `limit` checkpoints of session `id`, continuing after `cursor`.
    /// Checkpoint ids only grow and archiving keeps them, so pages stay
    /// disjoint and complete while checkpoints are added or the session moves
    /// to an archive.
    pub fn history_page(
        &self,
        id: &SessionId,
        filter: &HistoryFilter,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<HistoryPage> {
        let scope = filter.scope(id);
        let before = match cursor {
            Some(c) => int(scope.decode(c)?, "cursor")?,
            None => i64::MAX,
        };
        let (session, mut checkpoints) = self.with_history(id, |c, record| {
            if let Some(repo) = &filter.repo
                && !record.manifest.repos.contains_key(repo)
            {
                return Err(not_in_session(record, repo));
            }
            page_on(c, id, filter, before, limit.saturating_add(1))
        })?;
        let more = checkpoints.len() > limit;
        checkpoints.truncate(limit);
        let next = checkpoints
            .last()
            .filter(|_| more)
            .map(|last| scope.encode(last.id.get()));
        Ok(HistoryPage {
            session,
            checkpoints,
            next,
        })
    }

    /// Checkpoint `checkpoint` of session `id` with its entries.
    pub fn history_checkpoint(
        &self,
        id: &SessionId,
        checkpoint: CheckpointId,
    ) -> Result<(HistorySession, Checkpoint)> {
        self.with_history(id, |c, _| checkpoint_on(c, id, checkpoint))
    }

    /// Run `f` on the rows of session `id`, wherever they are. The store's
    /// tables and its archive index are read in one snapshot, so a session
    /// being archived is found in one or the other.
    fn with_history<T>(
        &self,
        id: &SessionId,
        f: impl Fn(&Connection, &SessionRecord) -> Result<T>,
    ) -> Result<(HistorySession, T)> {
        let found = self.read(|c| {
            let stored = load_session_by_id(c, id)?;
            let open = stored
                .as_ref()
                .is_some_and(|r| r.lifecycle != Lifecycle::Removed);
            // The index names a session once its shard has all of it. What is
            // still here of a removed one is then the rest of a move.
            if !open && let Some((shard_id, rel_path, archived)) = shard_of(c, id)? {
                return Ok(Found::Shard {
                    shard_id,
                    rel_path,
                    archived,
                });
            }
            let Some(record) = stored else {
                return Ok(Found::Nowhere);
            };
            refuse_partial(c, &record)?;
            let out = f(c, &record)?;
            Ok(Found::Store(record, out))
        })?;
        match found {
            Found::Store(record, out) => {
                let state = match record.lifecycle {
                    Lifecycle::Removed => HistoryState::Closed,
                    _ => HistoryState::Open,
                };
                Ok((HistorySession { record, state }, out))
            }
            Found::Shard {
                shard_id,
                rel_path,
                archived,
            } => self.archives.with_shard(&shard_id, &rel_path, |c| {
                read_txn(c, "read", |c| {
                    let record =
                        load_session_by_id(c, id)?.ok_or_else(|| not_in_shard(id, &shard_id))?;
                    refuse_partial(c, &record)?;
                    let out = f(c, &record)?;
                    let state = HistoryState::Archived { at: time(archived) };
                    Ok((HistorySession { record, state }, out))
                })
            }),
            Found::Nowhere => Err(no_history(id)),
        }
    }
}

/// `NoSuchSession` for a removed session gc has begun to delete. A read can
/// fall between two of its committed steps, and so can the end of a gc that
/// failed: then the archiver moves what is left. It must not pass for the
/// whole.
fn refuse_partial(c: &Connection, record: &SessionRecord) -> Result<()> {
    if record.lifecycle != Lifecycle::Removed || !gc_has_begun(c, record)? {
        return Ok(());
    }
    let id = &record.manifest.id;
    Err(err(
        Code::NoSuchSession,
        format!(
            "the store-wide gc has begun to delete session {id}; its history is no longer complete"
        ),
        json!({ "reason": "history_deleted", "session": id }),
    ))
}

/// Whether some of a closed session is gone. gc deletes whole checkpoints, the
/// oldest first but for lists that later ones share, and everything else with
/// the last of them (session_rows.rs).
/// Up to 0.3.14 it deleted the changes of all its sessions, then their
/// checkpoints, then their repos, so one that was interrupted may have left a
/// checkpoint without some of its changes, or repos without a checkpoint. The
/// latter look like a session that never had any: the caller, who knows how
/// long one is kept, decides.
fn gc_has_begun(c: &Connection, record: &SessionRecord) -> Result<bool> {
    // No session is created without a repo, and none loses one.
    if record.manifest.repos.is_empty() {
        return Ok(true);
    }
    let id = record.manifest.id.as_str();
    let (left, newest): (i64, Option<i64>) = c
        .query_row(
            "SELECT count(*), max(id) FROM checkpoints WHERE session = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql_read)?;
    // They were numbered from 1 without a gap.
    if newest.is_some_and(|n| left < n) {
        return Ok(true);
    }
    let changed: Option<(i64, i64)> = c
        .query_row(
            "SELECT id, entries FROM checkpoints WHERE session = ?1 AND entries > 0 ORDER BY id LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_read)?;
    let Some((checkpoint, recorded)) = changed else {
        return Ok(false);
    };
    let list = overlay_refs::source(c, id, checkpoint)?;
    let left: i64 = c
        .query_row(
            "SELECT count(*) FROM overlay_entries WHERE session = ?1 AND checkpoint = ?2",
            params![id, list],
            |r| r.get(0),
        )
        .map_err(sql_read)?;
    Ok(left < recorded)
}

/// The query of [`page_on`]. It reads checkpoints by primary key, newest
/// first, and so no further than to the end of the page.
fn page_sql(c: &Connection, filter: &HistoryFilter) -> Result<String> {
    let reasons = if filter.reasons.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = filter
            .reasons
            .iter()
            .map(|r| format!("'{}'", r.as_str()))
            .collect();
        format!("AND c.reason IN ({})", names.join(", "))
    };
    // Left out without a path: the engine would look at every list for it.
    let changes = if filter.path.is_none() {
        String::new()
    } else {
        let list = overlay_refs::source_expr(c)?;
        format!(
            "AND EXISTS (SELECT 1 FROM overlay_entries e \
                 WHERE e.session = c.session AND e.checkpoint = {list} \
                 AND (e.path = ?4 OR (e.path > ?5 AND e.path < ?6) \
                      OR e.from_path = ?4 OR (e.from_path > ?5 AND e.from_path < ?6)))"
        )
    };
    Ok(format!(
        "{HEADS} INDEXED BY sqlite_autoindex_checkpoints_1 {WITH_BASE} \
         WHERE c.session = ?1 AND c.id < ?2 AND (?3 IS NULL OR c.repo = ?3) {reasons} {changes} \
         ORDER BY c.id DESC LIMIT ?7"
    ))
}

fn page_on(
    c: &Connection,
    id: &SessionId,
    filter: &HistoryFilter,
    before: i64,
    limit: usize,
) -> Result<Vec<CheckpointInfo>> {
    let path = filter.path.as_ref().map(RepoPath::as_str);
    // What is under `p` sorts between `p/` and `p0`: `0` follows `/`.
    let under = path.map(|p| (format!("{p}/"), format!("{p}0"))).unzip();
    let mut st = c.prepare(&page_sql(c, filter)?).map_err(sql_read)?;
    let rows = st
        .query_map(
            params![
                id.as_str(),
                before,
                filter.repo.as_ref().map(RepoName::as_str),
                path,
                under.0,
                under.1,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            head_of,
        )
        .map_err(sql_read)?;
    rows.map(|h| info(h.map_err(sql_read)?)).collect()
}

/// Not `StrataError::not_in_session`, whose advice is to add the repo: the
/// session may be closed, and adding one gives it no past.
fn not_in_session(record: &SessionRecord, repo: &RepoName) -> StrataError {
    let m = &record.manifest;
    let has: Vec<&str> = m.repos.keys().map(RepoName::as_str).collect();
    err(
        Code::NoSuchRepo,
        format!("session {} has no {repo}; it has {}", m.id, has.join(", ")),
        json!({ "reason": "not_in_session", "session": m.id, "repo": repo, "repos": has }),
    )
}

fn no_history(id: &SessionId) -> StrataError {
    err(
        Code::NoSuchSession,
        format!("the store has no session {id}, open, closed or archived"),
        json!({ "reason": "no_history", "session": id }),
    )
}

fn not_in_shard(id: &SessionId, shard_id: &str) -> StrataError {
    corrupt(
        "archive_session_missing",
        format!("the archive index names shard {shard_id} for session {id}, which is not in it"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay_refs::tests::plan;

    /// A page ends the search, and a list is found from its checkpoint.
    #[test]
    fn a_page_reads_checkpoints_in_its_own_order() {
        let narrow = HistoryFilter {
            repo: Some(RepoName::try_from("app".to_string()).unwrap()),
            reasons: [ReasonKind::Manual].into(),
            path: Some(RepoPath::try_from("a.txt".to_string()).unwrap()),
        };
        for filter in [narrow, HistoryFilter::default()] {
            let steps = plan(|c| page_sql(c, &filter).unwrap());
            assert!(steps[0].ends_with("(session=? AND id<?)"), "{steps:#?}");
            let bad = |s: &String| s.ends_with("(session=?)") || s.contains("SORTER");
            assert!(!steps.iter().any(bad), "{steps:#?}");
        }
    }

    #[test]
    fn reason_names_are_the_wire_names() {
        for r in ReasonKind::ALL {
            assert_eq!(serde_json::to_value(r).unwrap(), r.as_str());
        }
    }
}
