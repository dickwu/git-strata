//! Publish records and the ref audit (store.md §5.9).

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use crate::sql::{Connection, OptionalExtension, Value as SqlValue, params};
use serde_json::{Value, json};
use strata_types::{
    Action, Batch, Code, CommitOid, ReleaseGroup, RepoName, SessionId, StrataError,
};

use crate::codec::*;
use crate::errors::{
    NOT_WRITTEN, bad_row, err, invalid, no_such_session, sql, sql_read, too_large,
};
use crate::sessions::session_lifecycle;
use crate::txn::Tx;
use crate::{PublishPhase, PublishRecord, RefChange, RefOp, RefOutcome, Result, Store};

fn w(op: &'static str) -> impl Fn(crate::sql::Error) -> StrataError {
    move |e| sql(e, op, NOT_WRITTEN)
}

fn no_such_publish(id: u64) -> StrataError {
    err(
        Code::InvalidInput,
        format!("no publish {id}"),
        json!({ "reason": "no_such_publish", "publish": id }),
    )
}

fn allowed(from: PublishPhase, to: PublishPhase) -> bool {
    matches!(
        (from, to),
        (PublishPhase::Running, PublishPhase::Done)
            | (PublishPhase::Running, PublishPhase::Unknown)
            | (PublishPhase::Unknown, PublishPhase::Done)
    )
}

fn publish_exists(c: &Connection, id: i64) -> crate::sql::SqlResult<bool> {
    Ok(
        c.query_row("SELECT 1 FROM publishes WHERE id = ?1", [id], |_| Ok(()))
            .optional()?
            .is_some(),
    )
}

type PublishHeader = (
    i64,
    String,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
);
type PublishItemRow = (i64, i64, String, String, i64, String);

const BIND_CHUNK: usize = 400;

fn placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn build_publish_record(
    header: PublishHeader,
    items: Vec<PublishItemRow>,
) -> Result<PublishRecord> {
    let (id, phase, started, ended, outcome, message) = header;
    let uid = seq(id, "publish id")?;
    let mut batches: Vec<Batch> = Vec::new();
    for (b, i, session, repo, cp, path) in items {
        let (b, i) = (nonneg(b, "publish batch")?, nonneg(i, "publish item")?);
        let cp = strata_types::CheckpointId::try_from(seq(cp, "publish checkpoint")?)
            .map_err(|_| bad_row("publish checkpoint out of range"))?;
        if b as usize == batches.len() {
            if i != 0 {
                return Err(bad_row(format!(
                    "publish {id} batch {b} does not start at item 0"
                )));
            }
            batches.push(Batch {
                session: parse(session, "publish session")?,
                repo: parse(repo, "publish repo")?,
                checkpoint: cp,
                paths: vec![],
            });
        } else if b as usize + 1 != batches.len() {
            return Err(bad_row(format!(
                "publish {id} skips batch {}",
                batches.len()
            )));
        } else {
            let last = batches.last().expect("batch");
            if last.session.as_str() != session
                || last.repo.as_str() != repo
                || last.checkpoint != cp
            {
                return Err(bad_row(format!(
                    "publish {id} batch {b} names two checkpoints"
                )));
            }
            if i as usize != last.paths.len() {
                return Err(bad_row(format!(
                    "publish {id} batch {b} skips item {}",
                    last.paths.len()
                )));
            }
        }
        batches
            .last_mut()
            .expect("batch")
            .paths
            .push(parse(path, "publish path")?);
    }
    if batches.is_empty() {
        return Err(bad_row(format!("publish {id} has no items")));
    }
    let phase = publish_phase_of(&phase)?;
    if (phase == PublishPhase::Running) != ended.is_none() {
        return Err(bad_row(format!("publish {id} phase and end time disagree")));
    }
    Ok(PublishRecord {
        message,
        group: ReleaseGroup { id: uid, batches },
        phase,
        started: time(started),
        ended: opt_time(ended),
        outcome: outcome
            .map(|o| from_json::<Value>(&o, "publish outcome"))
            .transpose()?,
    })
}

fn load_publish(
    c: &Connection,
    id: i64,
    phase: String,
    started: i64,
    ended: Option<i64>,
    outcome: Option<String>,
    message: Option<String>,
) -> Result<PublishRecord> {
    let mut st = c
        .prepare("SELECT batch, item, session, repo, checkpoint, path FROM publish_items WHERE publish = ?1 ORDER BY batch, item")
        .map_err(sql_read)?;
    let items: Vec<PublishItemRow> = st
        .query_map([id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })
        .map_err(sql_read)?
        .collect::<crate::sql::SqlResult<_>>()
        .map_err(sql_read)?;
    build_publish_record((id, phase, started, ended, outcome, message), items)
}

fn publishes_where(c: &Connection, cond: &str, arg: Option<i64>) -> Result<Vec<PublishRecord>> {
    let message = if crate::rm_state::user_version(c)? >= 6 {
        "message"
    } else {
        "NULL"
    };
    let mut st = c
        .prepare(&format!("SELECT id, phase, started_ns, ended_ns, outcome, {message} FROM publishes WHERE {cond} ORDER BY id"))
        .map_err(sql_read)?;
    let map = |r: &crate::sql::Row| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    };
    let rows: Vec<_> = match arg {
        Some(a) => st
            .query_map([a], map)
            .map_err(sql_read)?
            .collect::<crate::sql::SqlResult<_>>(),
        None => st
            .query_map([], map)
            .map_err(sql_read)?
            .collect::<crate::sql::SqlResult<_>>(),
    }
    .map_err(sql_read)?;
    rows.into_iter()
        .map(|(id, ph, s, e, o, m)| load_publish(c, id, ph, s, e, o, m))
        .collect()
}

fn pairing_ok(op: RefOp, outcome: RefOutcome) -> bool {
    match op {
        RefOp::UpdateRef => matches!(outcome, RefOutcome::Applied | RefOutcome::HeadMoved),
        RefOp::Push => matches!(
            outcome,
            RefOutcome::Pushed | RefOutcome::Refused | RefOutcome::Unknown
        ),
    }
}

/// Every batch names a session that exists and a checkpoint of it for the
/// batch's repo.
pub(crate) fn check_batches(c: &Connection, op: &'static str, batches: &[Batch]) -> Result<()> {
    for (i, b) in batches.iter().enumerate() {
        let sid = b.session.as_str();
        match session_lifecycle(c, sid).map_err(w(op))? {
            None => return Err(no_such_session(sid)),
            Some(lc) if lc == "removed" => return Err(no_such_session(sid)),
            Some(_) => {}
        }
        let cp = int(u64::from(b.checkpoint), "checkpoint")?;
        let repo: Option<String> = c
            .query_row(
                "SELECT repo FROM checkpoints WHERE session = ?1 AND id = ?2",
                params![sid, cp],
                |r| r.get(0),
            )
            .optional()
            .map_err(w(op))?;
        match repo {
            None => {
                return Err(err(
                    Code::NoSuchCheckpoint,
                    format!("no checkpoint {} in session {sid}", b.checkpoint),
                    json!({ "session": sid, "checkpoint": u64::from(b.checkpoint), "batch": i }),
                ));
            }
            Some(r) if r != b.repo.as_str() => {
                return Err(err(
                    Code::InvalidInput,
                    format!(
                        "checkpoint {} of {sid} is for {r}, batch {i} says {}",
                        b.checkpoint,
                        b.repo.as_str()
                    ),
                    json!({ "reason": "checkpoint_repo", "batch": i, "repo": b.repo.as_str(), "checkpoint_repo": r }),
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// What a publish row needs of its group and message.
pub(crate) fn check_publish(group: &ReleaseGroup, message: Option<&str>) -> Result<()> {
    if message.is_some_and(|m| m.is_empty() || m.len() > 65536 || m.contains('\0')) {
        return Err(invalid(
            "message",
            "publish message must be 1..=65536 bytes without NUL",
        ));
    }
    if group.batches.is_empty() {
        return Err(invalid("batches", "a publish needs at least one batch"));
    }
    for (i, b) in group.batches.iter().enumerate() {
        if b.paths.is_empty() {
            return Err(err(
                Code::InvalidInput,
                format!("batch {i} has no paths"),
                json!({ "reason": "paths", "batch": i }),
            ));
        }
    }
    Ok(())
}

/// The row of a publish that starts now, its items, and the rebase it plans.
/// `group` and `message` have passed [`check_publish`]. The new id.
pub(crate) fn insert_publish(
    c: &Connection,
    op: &'static str,
    group: &ReleaseGroup,
    message: Option<&str>,
    started: i64,
) -> Result<u64> {
    check_batches(c, op, &group.batches)?;
    let q = "SELECT COALESCE(MAX(id), 0) FROM publishes";
    let top: i64 = c.query_row(q, [], |r| r.get(0)).map_err(w(op))?;
    let id = top.max(0).checked_add(1);
    let id = id.ok_or_else(|| too_large("release_group_id"))?;
    c.execute(
        "INSERT INTO publishes (id, phase, started_ns, message) VALUES (?1, 'running', ?2, ?3)",
        params![id, started, message],
    )
    .map_err(w(op))?;
    let mut ins = c
        .prepare(
            "INSERT INTO publish_items (publish, batch, item, session, repo, checkpoint, path) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(w(op))?;
    for (bi, b) in group.batches.iter().enumerate() {
        let cp = int(u64::from(b.checkpoint), "checkpoint")?;
        for (pi, p) in b.paths.iter().enumerate() {
            ins.execute(params![
                id,
                bi as i64,
                pi as i64,
                b.session.as_str(),
                b.repo.as_str(),
                cp,
                p.as_str()
            ])
            .map_err(w(op))?;
        }
    }
    // rm-followups §1.6 rule 1: every session pair of the group
    // plans this publish before any ref moves.
    let pairs: Vec<(&str, &str)> = group
        .batches
        .iter()
        .map(|b| (b.session.as_str(), b.repo.as_str()))
        .collect();
    crate::rm_state::plan_publish(c, op, id, &pairs, started)?;
    Ok(id as u64)
}

impl Store {
    pub fn record_publish(&self, group: &ReleaseGroup, at: SystemTime) -> Result<u64> {
        self.record_publish_with_message(group, None, at)
    }

    pub fn record_publish_with_message(
        &self,
        group: &ReleaseGroup,
        message: Option<&str>,
        at: SystemTime,
    ) -> Result<u64> {
        const OP: &str = "record_publish";
        check_publish(group, message)?;
        let started = ns(at, "at")?;
        self.write(OP, |c| {
            insert_publish(c, OP, group, message, started).map(Tx::Commit)
        })
    }

    pub fn set_publish_phase(
        &self,
        id: u64,
        from: PublishPhase,
        to: PublishPhase,
        outcome: Option<&Value>,
        at: SystemTime,
    ) -> Result<bool> {
        const OP: &str = "set_publish_phase";
        if !allowed(from, to) {
            return Err(err(
                Code::InvalidInput,
                format!(
                    "publish phase {} → {} is not allowed",
                    publish_phase_text(from),
                    publish_phase_text(to)
                ),
                json!({ "reason": "transition", "from": publish_phase_text(from), "to": publish_phase_text(to) }),
            ));
        }
        let ended = ns(at, "at")?;
        let outcome = outcome.map(|o| to_json(o, "outcome")).transpose()?;
        let rid = int(id, "publish")?;
        self.write(OP, |c| {
            if !publish_exists(c, rid).map_err(w(OP))? {
                return Err(no_such_publish(id));
            }
            let n = c
                .execute(
                    "UPDATE publishes SET phase = ?3, ended_ns = ?4, outcome = COALESCE(?5, outcome) WHERE id = ?1 AND phase = ?2",
                    params![rid, publish_phase_text(from), publish_phase_text(to), ended, outcome],
                )
                .map_err(w(OP))?;
            Ok(if n == 1 { Tx::Commit(true) } else { Tx::Rollback(false) })
        })
    }

    /// Replace a publish row's outcome without changing its phase, only
    /// while the row is still at `phase` (publish.md §5.7 `assign` writes
    /// `outcome.assigned` on a closed row). `false` when the row moved on.
    pub fn set_publish_outcome(
        &self,
        id: u64,
        phase: PublishPhase,
        outcome: &Value,
    ) -> Result<bool> {
        const OP: &str = "set_publish_outcome";
        let outcome = to_json(outcome, "outcome")?;
        let rid = int(id, "publish")?;
        self.write(OP, |c| {
            if !publish_exists(c, rid).map_err(w(OP))? {
                return Err(no_such_publish(id));
            }
            let n = c
                .execute(
                    "UPDATE publishes SET outcome = ?3 WHERE id = ?1 AND phase = ?2",
                    params![rid, publish_phase_text(phase), outcome],
                )
                .map_err(w(OP))?;
            Ok(if n == 1 {
                Tx::Commit(true)
            } else {
                Tx::Rollback(false)
            })
        })
    }

    /// Every publish row, oldest first.
    pub fn publishes(&self) -> Result<Vec<PublishRecord>> {
        self.read(|c| publishes_where(c, "1 = 1", None))
    }

    pub fn publish_record(&self, id: u64) -> Result<Option<PublishRecord>> {
        let Ok(rid) = i64::try_from(id) else {
            return Ok(None);
        };
        self.read(|c| Ok(publishes_where(c, "id = ?1", Some(rid))?.pop()))
    }

    pub fn open_publishes(&self) -> Result<Vec<PublishRecord>> {
        self.read(|c| publishes_where(c, "phase IN ('running', 'unknown')", None))
    }

    /// Publishes touching any of the given (session, repo) sources, oldest first,
    /// with ALL batches and items of each matching publish preserved.
    pub fn publishes_for_sources(
        &self,
        sources: &[(SessionId, RepoName)],
    ) -> Result<Vec<PublishRecord>> {
        let mut by_session: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (sid, repo) in sources {
            by_session
                .entry(sid.as_str())
                .or_default()
                .insert(repo.as_str());
        }
        if by_session.is_empty() {
            return Ok(Vec::new());
        }
        self.read(|c| {
            let mut ids: BTreeSet<i64> = BTreeSet::new();
            for (sid, repos) in &by_session {
                let repo_list: Vec<&str> = repos.iter().copied().collect();
                for chunk in repo_list.chunks(BIND_CHUNK) {
                    let sql = format!(
                        "SELECT DISTINCT publish FROM publish_items WHERE session = ?1 AND repo IN ({})",
                        placeholders(2, chunk.len())
                    );
                    let mut bind: Vec<SqlValue> = Vec::with_capacity(1 + chunk.len());
                    bind.push(SqlValue::Text((*sid).to_string()));
                    for r in chunk {
                        bind.push(SqlValue::Text((*r).to_string()));
                    }
                    let mut st = c.prepare(&sql).map_err(sql_read)?;
                    for row in st.query_map(bind, |r| r.get::<_, i64>(0)).map_err(sql_read)? {
                        ids.insert(row.map_err(sql_read)?);
                    }
                }
            }
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let id_list: Vec<i64> = ids.into_iter().collect();
            let message = if crate::rm_state::user_version(c)? >= 6 { "message" } else { "NULL" };
            let mut headers: BTreeMap<i64, PublishHeader> = BTreeMap::new();
            let mut items_by_pub: BTreeMap<i64, Vec<PublishItemRow>> = BTreeMap::new();
            for chunk in id_list.chunks(BIND_CHUNK) {
                let ph = placeholders(1, chunk.len());
                let bind: Vec<SqlValue> = chunk.iter().copied().map(SqlValue::Integer).collect();
                let mut hst = c
                    .prepare(&format!("SELECT id, phase, started_ns, ended_ns, outcome, {message} FROM publishes WHERE id IN ({ph}) ORDER BY id"))
                    .map_err(sql_read)?;
                for row in hst
                    .query_map(bind.clone(), |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    })
                    .map_err(sql_read)?
                {
                    let h = row.map_err(sql_read)?;
                    headers.insert(h.0, h);
                }
                let mut ist = c
                    .prepare(&format!(
                        "SELECT publish, batch, item, session, repo, checkpoint, path FROM publish_items WHERE publish IN ({ph}) ORDER BY publish, batch, item"
                    ))
                    .map_err(sql_read)?;
                for row in ist
                    .query_map(bind, |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, String>(6)?,
                        ))
                    })
                    .map_err(sql_read)?
                {
                    let (pid, b, i, session, repo, cp, path) = row.map_err(sql_read)?;
                    items_by_pub.entry(pid).or_default().push((b, i, session, repo, cp, path));
                }
            }
            let mut out = Vec::with_capacity(headers.len());
            for (pid, header) in headers {
                let items = items_by_pub.remove(&pid).unwrap_or_default();
                out.push(build_publish_record(header, items)?);
            }
            Ok(out)
        })
    }

    pub fn record_ref_change(&self, change: &RefChange) -> Result<()> {
        const OP: &str = "record_ref_change";
        if !pairing_ok(change.op, change.outcome) {
            return Err(err(
                Code::InvalidInput,
                format!(
                    "{} cannot have outcome {}",
                    ref_op_text(change.op),
                    ref_outcome_text(change.outcome)
                ),
                json!({ "reason": "outcome", "op": ref_op_text(change.op), "outcome": ref_outcome_text(change.outcome) }),
            ));
        }
        if change.op == RefOp::UpdateRef && !change.ref_name.starts_with("refs/strata/") {
            return Err(err(
                Code::InvalidInput,
                format!(
                    "update_ref only touches refs/strata/, not {}",
                    change.ref_name
                ),
                json!({ "reason": "ref_name", "ref_name": change.ref_name }),
            ));
        }
        if change.ref_name.is_empty() {
            return Err(invalid("ref_name", "ref name is empty"));
        }
        let at = ns(change.at, "at")?;
        let publish = change.publish.map(|p| int(p, "publish")).transpose()?;
        let confirmed = change
            .confirmed
            .as_ref()
            .map(|a| to_json(a, "confirmed"))
            .transpose()?;
        self.write(OP, |c| {
            if let Some(p) = publish
                && !publish_exists(c, p).map_err(w(OP))?
            {
                return Err(no_such_publish(p as u64));
            }
            let top: i64 = c.query_row("SELECT COALESCE(MAX(id), 0) FROM refs_audit", [], |r| r.get(0)).map_err(w(OP))?;
            let id = top.max(0).checked_add(1).ok_or_else(|| too_large("refs_audit_id"))?;
            c.execute(
                "INSERT INTO refs_audit (id, at_ns, repo, op, ref_name, old_oid, new_oid, outcome, publish, confirmed, detail) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id,
                    at,
                    change.repo.as_str(),
                    ref_op_text(change.op),
                    change.ref_name,
                    change.old.as_ref().map(CommitOid::as_str),
                    change.new.as_str(),
                    ref_outcome_text(change.outcome),
                    publish,
                    confirmed,
                    change.detail
                ],
            )
            .map_err(w(OP))?;
            Ok(Tx::Commit(()))
        })
    }

    pub fn ref_changes(&self, publish: u64) -> Result<Vec<RefChange>> {
        let Ok(p) = i64::try_from(publish) else {
            return Ok(vec![]);
        };
        self.read(|c| {
            let mut st = c
                .prepare(
                    "SELECT id, at_ns, repo, op, ref_name, old_oid, new_oid, outcome, publish, confirmed, detail \
                     FROM refs_audit WHERE publish = ?1 ORDER BY at_ns, id",
                )
                .map_err(sql_read)?;
            let rows = st
                .query_map([p], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<i64>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                    ))
                })
                .map_err(sql_read)?;
            let mut out = Vec::new();
            for row in rows {
                let (id, at, repo, op, ref_name, old, new, outcome, publish, confirmed, detail) = row.map_err(sql_read)?;
                seq(id, "refs_audit id")?;
                out.push(RefChange {
                    at: time(at),
                    repo: parse(repo, "refs_audit repo")?,
                    op: ref_op_of(&op)?,
                    ref_name,
                    old: opt_parse(old, "refs_audit old_oid")?,
                    new: parse(new, "refs_audit new_oid")?,
                    outcome: ref_outcome_of(&outcome)?,
                    publish: publish.map(|p| seq(p, "refs_audit publish")).transpose()?,
                    confirmed: confirmed.map(|s| from_json::<Action>(&s, "refs_audit confirmed")).transpose()?,
                    detail,
                });
            }
            Ok(out)
        })
    }
}

pub(crate) fn publishes_for_session_on(
    c: &Connection,
    session: &SessionId,
) -> Result<Vec<PublishRecord>> {
    let mut ids: BTreeSet<i64> = BTreeSet::new();
    {
        let mut st = c
            .prepare("SELECT DISTINCT publish FROM publish_items WHERE session = ?1")
            .map_err(sql_read)?;
        for row in st
            .query_map([session.as_str()], |r| r.get::<_, i64>(0))
            .map_err(sql_read)?
        {
            ids.insert(row.map_err(sql_read)?);
        }
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let id_list: Vec<i64> = ids.into_iter().collect();
    let message = if crate::rm_state::user_version(c)? >= 6 {
        "message"
    } else {
        "NULL"
    };
    let mut headers: BTreeMap<i64, PublishHeader> = BTreeMap::new();
    let mut items_by_pub: BTreeMap<i64, Vec<PublishItemRow>> = BTreeMap::new();
    for chunk in id_list.chunks(BIND_CHUNK) {
        let ph = placeholders(1, chunk.len());
        let bind: Vec<SqlValue> = chunk.iter().copied().map(SqlValue::Integer).collect();
        let mut hst = c
            .prepare(&format!(
                "SELECT id, phase, started_ns, ended_ns, outcome, {message} FROM publishes WHERE id IN ({ph}) ORDER BY id"
            ))
            .map_err(sql_read)?;
        for row in hst
            .query_map(bind.clone(), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(sql_read)?
        {
            let h = row.map_err(sql_read)?;
            headers.insert(h.0, h);
        }
        let mut ist = c
            .prepare(&format!(
                "SELECT publish, batch, item, session, repo, checkpoint, path FROM publish_items WHERE publish IN ({ph}) ORDER BY publish, batch, item"
            ))
            .map_err(sql_read)?;
        for row in ist
            .query_map(bind, |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })
            .map_err(sql_read)?
        {
            let (pid, b, i, sess, repo, cp, path) = row.map_err(sql_read)?;
            items_by_pub
                .entry(pid)
                .or_default()
                .push((b, i, sess, repo, cp, path));
        }
    }
    let mut out = Vec::with_capacity(headers.len());
    for (pid, header) in headers {
        let items = items_by_pub.remove(&pid).unwrap_or_default();
        out.push(build_publish_record(header, items)?);
    }
    Ok(out)
}
