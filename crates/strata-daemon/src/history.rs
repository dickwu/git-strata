//! A session's checkpoint history, read only (daemon.md "Session history"):
//! `history_list`, `history_show`, `history_diff`. The CLI calls the same
//! functions on a store it opened itself when no daemon is listening.
//!
//! A session is named by its exact id and nothing else. A closed or archived
//! one is read where it is and stays closed.

use std::collections::BTreeSet;
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_overlay::{DiffLimits, ExportRequest, Version, diff_versions, export_checkpoint};
use strata_store::{
    CheckpointInfo, CursorScope, HistoryFilter, HistorySession, HistoryState, Store,
};
use strata_types::{
    BaseGen, BlobId, Checkpoint, CheckpointId, Code, EntryKind, OverlayEntry, RepoPath, SessionId,
    StrataError,
};

use crate::archive::{checkpoint_json, fmt_opt_time, fmt_time};
use crate::rpc::{HistoryDiffParams, HistoryListParams, HistoryShowParams};
use crate::{Result, STORE_GC_KEEP};

/// A number the caller may choose. One out of bounds is refused, not quietly
/// replaced: a shorter answer than asked for must not pass for all there is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub field: &'static str,
    pub min: u64,
    pub default: u64,
    pub max: u64,
}

/// Checkpoints in one `history_list` page.
pub const LIST_LIMIT: Bounds = Bounds {
    field: "limit",
    min: 1,
    default: 50,
    max: 500,
};
/// Changed paths in one `history_show` page.
pub const SHOW_LIMIT: Bounds = Bounds {
    field: "limit",
    min: 1,
    default: 200,
    max: 2000,
};
/// `DiffLimits` of `history_diff`.
pub const MAX_FILES: Bounds = Bounds {
    field: "max_files",
    min: 1,
    default: 200,
    max: 2000,
};
pub const MAX_FILE_BYTES: Bounds = Bounds {
    field: "max_file_bytes",
    min: 0,
    default: 1 << 20,
    max: 16 << 20,
};
pub const MAX_TEXT_BYTES: Bounds = Bounds {
    field: "max_text_bytes",
    min: 0,
    default: 256 << 10,
    max: 4 << 20,
};

impl Bounds {
    fn check(&self, given: Option<u64>) -> Result<u64> {
        let Bounds {
            field,
            min,
            default,
            max,
        } = *self;
        let n = given.unwrap_or(default);
        if (min..=max).contains(&n) {
            return Ok(n);
        }
        Err(StrataError::new(
            Code::InvalidInput,
            format!("{field} is {min} to {max}, not {n}"),
        )
        .with_detail(json!({ "reason": "limit", "field": field, "min": min, "max": max })))
    }
}

/// `history_list`: checkpoints, newest first.
pub fn list(store: &Store, p: &HistoryListParams) -> Result<Value> {
    let limit = LIST_LIMIT.check(p.limit)? as usize;
    let filter = HistoryFilter {
        repo: p.repo.clone(),
        reasons: p.reasons.iter().copied().collect(),
        path: p.path.clone(),
    };
    let page = store
        .history_page(&p.session, &filter, p.cursor.as_deref(), limit)
        .map_err(may_be_reaped)?;
    if page.checkpoints.is_empty() {
        refuse_emptied(store, &p.session)?;
    }
    let checkpoints = page.checkpoints.iter().map(checkpoint_json);
    Ok(json!({
        "session": session_json(&page.session)?,
        "checkpoints": checkpoints.collect::<Result<Vec<_>>>()?,
        "next_cursor": page.next,
    }))
}

/// `history_show`: one checkpoint and what it recorded, ascending by path.
pub fn show(store: &Store, p: &HistoryShowParams) -> Result<Value> {
    let limit = SHOW_LIMIT.check(p.limit)? as usize;
    // A checkpoint never changes, so a page may start at an offset.
    let scope = CursorScope::new(&json!(["changes", p.session, p.checkpoint, "path asc"]));
    let from = offset(&scope, p.cursor.as_deref())?;
    let (session, cp) = checkpoint(store, &p.session, p.checkpoint)?;
    let rest = cp.entries.get(from..).unwrap_or_default();
    let shown = &rest[..rest.len().min(limit)];
    let next = from + shown.len();
    let changes = shown.iter().map(|e| change_json(store, e));
    Ok(json!({
        "session": session_json(&session)?,
        "checkpoint": checkpoint_json(&info(&cp))?,
        "base_stored": store.has_base_gen(&cp.base)? && store.base_dir(&cp.base).is_dir(),
        "changes": changes.collect::<Result<Vec<_>>>()?,
        "next_cursor": (next < cp.entries.len()).then(|| scope.encode(next as u64)),
    }))
}

/// `history_diff`: each side is rebuilt from its own base, so checkpoints on
/// different bases compare as whole versions of the repo.
pub fn diff(store: &Store, p: &HistoryDiffParams) -> Result<Value> {
    let limits = DiffLimits {
        files: MAX_FILES.check(p.max_files)? as usize,
        file_bytes: MAX_FILE_BYTES.check(p.max_file_bytes)?,
        text_bytes: MAX_TEXT_BYTES.check(p.max_text_bytes)?,
    };
    let paths: BTreeSet<&RepoPath> = p.paths.iter().collect();
    let paths: Vec<RepoPath> = paths.into_iter().cloned().collect();
    let scope = CursorScope::new(&json!(["diff", p.session, p.from, p.to, paths, "path asc"]));
    let skip = offset(&scope, p.cursor.as_deref())?;

    let (session, to) = checkpoint(store, &p.session, p.to)?;
    let from = match p.from {
        Some(id) => Some(checkpoint(store, &p.session, id)?.1),
        None => None,
    };
    let (old, new) = versions(store, from.as_ref(), &to).map_err(|e| may_be_gone(e, &session))?;
    let d = diff_versions(store, &old, &new, &paths, skip, &limits)?;
    let old_base = from.as_ref().map_or(&to.base, |cp| &cp.base);
    Ok(json!({
        "session": session_json(&session)?,
        "repo": to.repo,
        "from": side_json(from.as_ref(), old_base)?,
        "to": side_json(Some(&to), &to.base)?,
        "same_base": *old_base == to.base,
        "totals": d.totals,
        "files": d.files,
        "truncated": d.truncated,
        "truncation": d.truncation,
        "limits": {
            MAX_FILES.field: limits.files,
            MAX_FILE_BYTES.field: limits.file_bytes,
            MAX_TEXT_BYTES.field: limits.text_bytes,
        },
        "next_cursor": d.next.map(|n| scope.encode(n as u64)),
    }))
}

/// `git-strata history export`. It is no RPC method: the CLI runs it as the
/// caller, so it creates files only where the caller itself could. A daemon
/// writing to a path a client chose would let a sandboxed agent out.
pub fn export(
    store: &Store,
    id: &SessionId,
    checkpoint_id: CheckpointId,
    req: &ExportRequest,
) -> Result<Value> {
    let (session, cp) = checkpoint(store, id, checkpoint_id)?;
    let done = export_checkpoint(store, &cp, req).map_err(|e| may_be_gone(e, &session))?;
    Ok(json!({
        "session": session_json(&session)?,
        "checkpoint": checkpoint_json(&info(&cp))?,
        "target": done.target,
        "files": done.files,
        "symlinks": done.symlinks,
        "bytes": done.bytes,
    }))
}

fn checkpoint(
    store: &Store,
    session: &SessionId,
    id: CheckpointId,
) -> Result<(HistorySession, Checkpoint)> {
    store
        .history_checkpoint(session, id)
        .map_err(|e| match e.code {
            Code::NoSuchCheckpoint => refuse_emptied(store, session).err().unwrap_or(e),
            _ => may_be_reaped(e),
        })
}

/// The version `from` recorded, or without one the base of `to`; and `to`'s.
fn versions(
    store: &Store,
    from: Option<&Checkpoint>,
    to: &Checkpoint,
) -> Result<(Version, Version)> {
    if let Some(cp) = from.filter(|cp| cp.repo != to.repo) {
        return Err(StrataError::new(
            Code::InvalidInput,
            format!(
                "checkpoint {} is of {} and checkpoint {} of {}; compare two of one repo",
                cp.id, cp.repo, to.id, to.repo
            ),
        )
        .with_detail(json!({ "reason": "repo_mismatch", "from": cp.repo, "to": to.repo })));
    }
    let new = Version::of_checkpoint(store, to)?;
    let old = match from {
        None => new.without_changes(),
        Some(cp) if cp.base == to.base => new.with_checkpoint(cp)?,
        Some(cp) => Version::of_checkpoint(store, cp)?,
    };
    Ok((old, new))
}

fn offset(scope: &CursorScope, cursor: Option<&str>) -> Result<usize> {
    let key = cursor.map(|c| scope.decode(c)).transpose()?;
    Ok(usize::try_from(key.unwrap_or(0)).unwrap_or(usize::MAX))
}

fn info(cp: &Checkpoint) -> CheckpointInfo {
    CheckpointInfo {
        id: cp.id,
        repo: cp.repo.clone(),
        base: cp.base.clone(),
        at: cp.at,
        reason: cp.reason.clone(),
        entries: cp.entries.len() as u64,
    }
}

fn side_json(cp: Option<&Checkpoint>, base: &BaseGen) -> Result<Value> {
    Ok(json!({
        "checkpoint": cp.map(|cp| cp.id),
        "at": fmt_opt_time(cp.map(|cp| cp.at))?,
        "base": base,
    }))
}

/// The recorded entry, the size of its content, and whether that is stored.
fn change_json(store: &Store, e: &OverlayEntry) -> Result<Value> {
    let mut out = json!(e);
    if let Some(blob) = blob_of(&e.kind) {
        let size = store.blob_size(blob)?;
        out["size"] = json!(size);
        out["stored"] = json!(size.is_some());
    }
    Ok(out)
}

fn blob_of(kind: &EntryKind) -> Option<&BlobId> {
    match kind {
        EntryKind::Deleted => None,
        EntryKind::Added { blob }
        | EntryKind::Modified { blob }
        | EntryKind::Untracked { blob }
        | EntryKind::Renamed { blob, .. } => Some(blob),
    }
}

fn state_name(s: HistoryState) -> &'static str {
    match s {
        HistoryState::Open => "open",
        HistoryState::Closed => "closed",
        HistoryState::Archived { .. } => "archived",
    }
}

fn session_json(s: &HistorySession) -> Result<Value> {
    let r = &s.record;
    let archived = match s.state {
        HistoryState::Archived { at } => Some(at),
        _ => None,
    };
    Ok(json!({
        "id": r.manifest.id,
        "ticket": r.manifest.ticket,
        "state": state_name(s.state),
        "repos": r.manifest.repos.keys().collect::<Vec<_>>(),
        "created": fmt_time(r.created)?,
        "removed": fmt_opt_time(r.removed)?,
        "archived": fmt_opt_time(archived)?,
        "retention": retention_json(s)?,
    }))
}

fn keep_days() -> u64 {
    STORE_GC_KEEP.as_secs() / 86_400
}

/// How long the history of a session that is no longer open lasts: from
/// `reclaimable_from` on `gc --store` may delete it (`null`: it does not);
/// without `content_pinned` any gc may already have taken file contents.
fn retention_json(s: &HistorySession) -> Result<Value> {
    Ok(match s.state {
        HistoryState::Open => Value::Null,
        HistoryState::Closed => json!({
            "days": keep_days(),
            "reclaimable_from": fmt_opt_time(s.record.removed.map(|t| t + STORE_GC_KEEP))?,
            "content_pinned": true,
        }),
        HistoryState::Archived { .. } => json!({
            "days": null,
            "reclaimable_from": null,
            "content_pinned": false,
        }),
    })
}

/// Whether the store-wide gc may have begun on `s` (before it was archived,
/// if it was).
fn past_retention(s: &HistorySession) -> bool {
    let until = match s.state {
        HistoryState::Open => return false,
        HistoryState::Closed => SystemTime::now(),
        HistoryState::Archived { at } => at,
    };
    s.record
        .removed
        .is_some_and(|closed| closed + STORE_GC_KEEP <= until)
}

/// `history_deleted` if `id` is past its retention without a checkpoint of any
/// kind: a gc up to 0.3.14 deleted them before the session itself, and what an
/// interrupted one left would pass for a session that never had one.
fn refuse_emptied(store: &Store, id: &SessionId) -> Result<()> {
    let page = store
        .history_page(id, &HistoryFilter::default(), None, 1)
        .map_err(may_be_reaped)?;
    if !page.checkpoints.is_empty() || !past_retention(&page.session) {
        return Ok(());
    }
    let e = StrataError::new(
        Code::NoSuchSession,
        format!("session {id} has no checkpoint left"),
    )
    .with_detail(json!({ "reason": "history_deleted", "session": id }));
    Err(may_be_reaped(e))
}

fn reason_of(e: &StrataError) -> Option<&str> {
    e.detail.as_ref()?.get("reason")?.as_str()
}

/// `e`, with the retention behind a session that is not there, or not whole.
fn may_be_reaped(mut e: StrataError) -> StrataError {
    let or_never = match reason_of(&e) {
        Some("history_deleted") => "",
        Some("no_history") => ", and leaves nothing to tell it from an id that never existed",
        _ => return e,
    };
    let days = keep_days();
    e.message = format!(
        "{}; `git-strata gc --store` deletes a session {days} days after it closed unless it was \
         archived by then{or_never}",
        e.message
    );
    e.detail.get_or_insert_with(|| json!({}))["retention_days"] = json!(days);
    e
}

/// `e`, with why content of `session` can be missing.
fn may_be_gone(mut e: StrataError, session: &HistorySession) -> StrataError {
    if matches!(reason_of(&e), Some("base_missing" | "content_missing")) {
        if let HistoryState::Archived { .. } = session.state {
            e.message = format!(
                "{}; session {} is archived, and an archive keeps what changed but not the bases \
                 and file contents a gc reclaims",
                e.message, session.record.manifest.id
            );
        }
        let detail = e.detail.get_or_insert_with(|| json!({}));
        detail["session_state"] = json!(state_name(session.state));
    }
    e
}
