//! rm-followups §1.6: the `rebase_pending` protocol's git side. Every
//! function here that writes runs under the repo write lock (the caller
//! holds it), except [`attempt`], which takes the locks itself. All of it is
//! best-effort after the first visible write: a store or git error is
//! logged and the row is left for the next reconstruction.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_gitio::{Git, remote_ref};
use strata_store::{
    PendingChange, PendingSource, PublishPhase, RebasePending, RefOp, RefOutcome, ReplayPlan,
    SESSION_IDLE, Store,
};
use strata_types::{BaseGen, Code, CommitOid, RepoConfig, RepoName, SessionId, TreeOid};

use crate::rebase::{Attempt, MovePolicy, RebaseReport, deferred};
use crate::{Ctx, Result, anchor_ref, chain_ref};

const REMOTE: &str = "origin";

/// What the protocol needs of one repo: its store, git and publish branch.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub store: &'a Store,
    pub git: &'a Git,
    pub repo: &'a RepoName,
    pub branch: &'a str,
}

impl<'a> Scope<'a> {
    pub fn of(ctx: &'a Ctx<'a>) -> Self {
        Scope {
            store: ctx.store,
            git: ctx.git,
            repo: ctx.repo,
            branch: &ctx.cfg.publish.branch,
        }
    }
}

fn oid(s: &str) -> Option<CommitOid> {
    CommitOid::try_from(s.to_string()).ok()
}

fn warn(what: &str, s: &SessionId, e: &strata_types::StrataError) {
    tracing::warn!(session = %s, error = %e.message, "rebase_pending: {what} failed");
}

fn tip_reaches(git: &Git, r: &str, c: &CommitOid) -> bool {
    match git.read_ref(r) {
        Ok(Some(tip)) => git.is_ancestor(c, &tip).unwrap_or(false),
        _ => false,
    }
}

/// §1.6: `c` is reachable from the publish chain ref or the tracking ref.
pub fn reachable(sc: Scope, c: &CommitOid) -> bool {
    tip_reaches(sc.git, &chain_ref(sc.branch), c)
        || tip_reaches(sc.git, &remote_ref(REMOTE, sc.branch), c)
}

/// `c` is reachable from the tracking ref (what was pushed).
pub fn pushed(sc: Scope, c: &CommitOid) -> bool {
    tip_reaches(sc.git, &remote_ref(REMOTE, sc.branch), c)
}

fn reread(sc: Scope, s: &SessionId) -> Option<RebasePending> {
    match sc.store.rebase_pending_of(s, sc.repo) {
        Ok(r) => r,
        Err(e) => {
            warn("read", s, &e);
            None
        }
    }
}

/// Rule 2's validation of the row's other targets: a planned replay target
/// is adopted when the chain reaches it, else cleared; a committed target
/// that neither ref reaches is discarded (`stale_target`).
fn validate(sc: Scope, row: RebasePending) -> Option<RebasePending> {
    validate_with(sc, row, &mut |c| reachable(sc, c))
}

fn validate_with(
    sc: Scope,
    row: RebasePending,
    reaches: &mut dyn FnMut(&CommitOid) -> bool,
) -> Option<RebasePending> {
    let s = row.session.clone();
    let mut changed = false;
    if let Some(ph) = row.planned_head.as_deref() {
        let adopt = oid(ph).is_some_and(|c| tip_reaches(sc.git, &chain_ref(sc.branch), &c));
        if let Err(e) = sc
            .store
            .settle_planned(&s, sc.repo, ph, adopt, SystemTime::now())
        {
            warn("settle_planned", &s, &e);
        }
        changed = true;
    }
    let row = if changed { reread(sc, &s)? } else { row };
    if let Some(q) = row.head.as_deref()
        && !oid(q).is_some_and(|c| reaches(&c))
    {
        tracing::warn!(session = %s, head = q, "rebase_pending: the committed target is unreachable; discarded");
        if let Err(e) = sc.store.discard_pending_target(
            &s,
            sc.repo,
            row.rev,
            "stale_target",
            &json!({ "head": q }),
            SystemTime::now(),
        ) {
            warn("discard_pending_target", &s, &e);
        }
        return reread(sc, &s);
    }
    Some(row)
}

/// Rules 2/3: publish `id` landed `commit` (tree `tree`) for `s`. The plan
/// is cleared; the commit becomes the committed target unless a committed
/// target it does not descend from is kept (`RebaseTargetConflict`).
fn promote_one(
    sc: Scope,
    s: &SessionId,
    id: u64,
    commit: &CommitOid,
    tree: &TreeOid,
    reason: &str,
) {
    let Some(row) = reread(sc, s) else { return };
    let Some(row) = validate(sc, row) else { return };
    if row.planned_publish != Some(id) {
        return;
    }
    let fits = match row.head.as_deref().and_then(oid) {
        None => true,
        Some(q) => sc.git.is_ancestor(&q, commit).unwrap_or(false),
    };
    if !fits {
        tracing::warn!(session = %s, publish = id, kept = ?row.head, "RebaseTargetConflict: the committed target is kept");
    }
    let target = fits.then_some((commit.as_str(), tree.as_str()));
    if let Err(e) =
        sc.store
            .promote_pending(s, sc.repo, row.rev, id, target, reason, SystemTime::now())
    {
        warn("promote_pending", s, &e);
    }
}

/// Rule 2, under the repo lock right after `commit_into` returned Ok.
pub(crate) fn promote_published(
    sc: Scope,
    sessions: &[SessionId],
    id: u64,
    commit: &CommitOid,
    tree: &TreeOid,
) {
    for s in sessions {
        promote_one(sc, s, id, commit, tree, "pending");
    }
}

/// Rules 3/5 for a publish that failed under the repo lock: a promoted
/// commit is marked `publish_unfinished`; a plan is resolved by the
/// reachability of `written`, else cleared.
pub(crate) fn resolve_failed(
    sc: Scope,
    sessions: &[SessionId],
    id: u64,
    written: Option<&CommitOid>,
) {
    for s in sessions {
        let Some(row) = reread(sc, s) else { continue };
        if let Some(c) = written
            && row.head.as_deref() == Some(c.as_str())
            && row.planned_publish.is_none()
        {
            if let Err(e) = sc
                .store
                .set_pending_reason(s, sc.repo, row.rev, "publish_unfinished")
            {
                warn("set_pending_reason", s, &e);
            }
            continue;
        }
        if row.planned_publish != Some(id) {
            continue;
        }
        match written {
            Some(c) if reachable(sc, c) => match sc.git.tree_of(c) {
                Ok(t) => promote_one(sc, s, id, c, &t, "publish_unfinished"),
                Err(e) => warn("tree_of", s, &e),
            },
            _ => clear_plan(sc, s, id),
        }
    }
}

/// Rule 5 after the lock: the publish wrote `commit` but did not finish
/// (the post-publish rebase or the row's close failed), so each session
/// still targeting it is `publish_unfinished`.
pub(crate) fn mark_unfinished(sc: Scope, sessions: &[SessionId], commit: &CommitOid) {
    for s in sessions {
        let Some(row) = reread(sc, s) else { continue };
        if row.head.as_deref() != Some(commit.as_str()) {
            continue;
        }
        if let Err(e) = sc
            .store
            .set_pending_reason(s, sc.repo, row.rev, "publish_unfinished")
        {
            warn("set_pending_reason", s, &e);
        }
    }
}

/// Rule 3 with no lock held: only the plan of `id` goes (nothing was
/// written, so there is nothing to resolve).
pub(crate) fn clear_plan(sc: Scope, s: &SessionId, id: u64) {
    if let Err(e) = sc.store.clear_planned_publish(s, sc.repo, id) {
        warn("clear_planned_publish", s, &e);
    }
}

/// The commit publish `id` wrote, if any record of it is left: the row's
/// outcome, the applied chain-ref change, or the chain commit whose
/// subject names it.
fn commit_of(sc: Scope, id: u64, outcome: Option<&Value>) -> Option<CommitOid> {
    if let Some(c) = outcome
        .and_then(|o| o.get("commit"))
        .and_then(Value::as_str)
        .and_then(oid)
    {
        return Some(c);
    }
    if let Ok(changes) = sc.store.ref_changes(id)
        && let Some(c) = changes.iter().find(|c| {
            c.op == RefOp::UpdateRef
                && c.outcome == RefOutcome::Applied
                && c.ref_name == chain_ref(sc.branch)
        })
    {
        return Some(c.new.clone());
    }
    let tip = sc.git.read_ref(&chain_ref(sc.branch)).ok().flatten()?;
    let anchor = sc.git.read_ref(&anchor_ref(sc.branch)).ok().flatten()?;
    let subject = format!("strata publish {id} ({})", sc.repo);
    let identity = format!("{id} ({})", sc.repo);
    let list = sc.git.commits_between_trailers(&anchor, &tip, 500).ok()?;
    list.iter()
        .find(|c| c.publishes.iter().any(|v| v == &identity))
        .or_else(|| {
            list.iter()
                .find(|c| c.publishes.is_empty() && c.subject == subject)
        })
        .map(|c| c.oid.clone())
}

/// Rule 4: reconstruct every row of the repo. The caller holds the repo
/// write lock (daemon start step 10, replay start, T2's try-lock step).
///
/// Every session that is left behind has a row, for days if nobody uses it,
/// and nearly all of them name main's tip: git is asked once for each target.
pub fn reconstruct(sc: Scope) -> Result<()> {
    let mut known = BTreeMap::new();
    let mut reaches = |c: &CommitOid| {
        *known
            .entry(c.clone())
            .or_insert_with_key(|c| reachable(sc, c))
    };
    let rows: Vec<RebasePending> = sc
        .store
        .rebase_pending(None)?
        .into_iter()
        .filter(|r| r.repo == *sc.repo)
        .collect();
    for row in rows {
        let s = row.session.clone();
        let Some(row) = validate_with(sc, row, &mut reaches) else {
            continue;
        };
        let Some(id) = row.planned_publish else {
            continue;
        };
        let rec = match sc.store.publish_record(id) {
            Ok(r) => r,
            Err(e) => {
                warn("publish_record", &s, &e);
                continue;
            }
        };
        if rec
            .as_ref()
            .is_some_and(|r| r.phase == PublishPhase::Running)
        {
            continue;
        }
        let outcome = rec.as_ref().and_then(|r| r.outcome.as_ref());
        match commit_of(sc, id, outcome).filter(&mut reaches) {
            Some(c) => {
                let clean = rec.as_ref().is_some_and(|r| r.phase == PublishPhase::Done)
                    && outcome.is_some_and(|o| {
                        o.get("error").is_none_or(Value::is_null)
                            && o.get("stopped").is_none_or(Value::is_null)
                    });
                match sc.git.tree_of(&c) {
                    Ok(t) => promote_one(
                        sc,
                        &s,
                        id,
                        &c,
                        &t,
                        if clean {
                            "pending"
                        } else {
                            "publish_unfinished"
                        },
                    ),
                    Err(e) => warn("tree_of", &s, &e),
                }
            }
            None => clear_plan(sc, &s, id),
        }
    }
    Ok(())
}

/// Replay (§1.6): before the ref transaction, under the repo lock and
/// after [`reconstruct`]. (a) rows whose committed target was replayed are
/// retargeted to the copy; (b) sessions whose head was replayed are
/// enrolled: insert-only against committed targets (a copy that does not
/// strictly descend from the existing target loses, with a
/// `RebaseTargetConflict` warning). A move that waits for forks counts as no
/// target, so its session goes with its own commit or not at all. Nor does a
/// session go that is merely behind main: the catch-up pass has it follow the
/// new main, if anybody uses it. Returns what was planned, for
/// [`adopt_replay`].
pub fn plan_replay(
    sc: Scope,
    map: &[(CommitOid, CommitOid)],
    heads: &[(SessionId, CommitOid)],
) -> Result<Vec<ReplayPlan>> {
    let copy_of = |c: &str| {
        map.iter()
            .find(|(o, _)| o.as_str() == c)
            .map(|(_, n)| n.clone())
    };
    let fixed = sc.store.fixed_bases()?;
    let rows: Vec<RebasePending> = sc
        .store
        .rebase_pending(None)?
        .into_iter()
        .filter(|r| r.repo == *sc.repo && !fixed.holds(r))
        .collect();
    let replaced = |s: &SessionId| {
        let mut own = heads.iter().filter(|(h, _)| h == s);
        own.any(|(_, head)| copy_of(head.as_str()).is_some())
    };
    let mut planned: Vec<(SessionId, CommitOid)> = Vec::new();
    for r in &rows {
        if r.source == PendingSource::Main && !replaced(&r.session) {
            continue;
        }
        if let Some(n) = r.head.as_deref().and_then(copy_of) {
            planned.push((r.session.clone(), n));
        }
    }
    for (s, head) in heads {
        let Some(e) = copy_of(head.as_str()) else {
            continue;
        };
        let existing = planned
            .iter()
            .find(|(p, _)| p == s)
            .map(|(_, n)| n.clone())
            .or_else(|| {
                rows.iter()
                    .find(|r| r.session == *s)
                    .and_then(|r| r.head.as_deref())
                    .and_then(oid)
            });
        match existing {
            None => planned.push((s.clone(), e)),
            Some(x) if x == e => {}
            Some(x) => {
                if sc.git.is_ancestor(&x, &e).unwrap_or(false) {
                    planned.retain(|(p, _)| p != s);
                    planned.push((s.clone(), e));
                } else if !sc.git.is_ancestor(&e, &x).unwrap_or(false) {
                    tracing::warn!(session = %s, kept = %x, replayed = %e, "RebaseTargetConflict: the existing target is kept");
                }
            }
        }
    }
    let mut plans = Vec::new();
    for (s, c) in planned {
        let tree = sc.git.tree_of(&c)?;
        plans.push(ReplayPlan {
            session: s,
            planned_head: c.as_str().to_owned(),
            planned_tree: tree.as_str().to_owned(),
        });
    }
    sc.store.plan_replay(sc.repo, &plans, SystemTime::now())?;
    Ok(plans)
}

/// Replay, after the ref transaction: each plan becomes the committed
/// target when the chain reaches it, else it is cleared.
pub fn adopt_replay(sc: Scope, plans: &[ReplayPlan]) {
    for p in plans {
        let adopt =
            oid(&p.planned_head).is_some_and(|c| tip_reaches(sc.git, &chain_ref(sc.branch), &c));
        if let Err(e) = sc.store.settle_planned(
            &p.session,
            sc.repo,
            &p.planned_head,
            adopt,
            SystemTime::now(),
        ) {
            warn("settle_planned", &p.session, &e);
        }
    }
}

/// One attempt of a row's committed target under `policy` (T1 after a
/// publish or replay, T2 later). A move consumes the row in its finishing
/// transaction; a deferral is recorded on the attempted rev only.
pub fn attempt(ctx: &Ctx, row: &RebasePending, policy: MovePolicy) -> Result<Option<RebaseReport>> {
    let (Some(head), Some(tree)) = (row.head.as_deref().and_then(oid), row.tree.as_deref()) else {
        return Ok(None);
    };
    let Ok(tree) = TreeOid::try_from(tree.to_string()) else {
        return Ok(None);
    };
    // Rule 5 [Codex P2 B5]: a target that must reach the tracking ref
    // first (a failed publish's commit, a replay's copy) waits for T2.
    if needs_push(Scope::of(ctx), ctx.cfg, row, &head) {
        return Ok(None);
    }
    let s = &row.session;
    let deps = crate::rebase::workspace_base(ctx, s)?.deps;
    let g = BaseGen {
        repo: ctx.repo.clone(),
        tree,
        deps,
    };
    let r = crate::rebase::defer_fenced(crate::rebase::rebase_one_with(
        ctx,
        s,
        &g,
        &head,
        policy,
        Attempt {
            consume: Some(row.rev),
            ..Attempt::default()
        },
    ))?;
    note_outcome(ctx, row, &r);
    crate::rebase::observe_after(ctx, s, &g, &head);
    Ok(Some(r))
}

// ---- T2: the catch-up pass -------------------------------------------------

/// The longest wait between two catch-up attempts of one row.
pub const BACKOFF_CAP: Duration = Duration::from_secs(30 * 60);

/// T2's wait after `attempts` deferrals: Q, 2Q, 4Q … capped at
/// [`BACKOFF_CAP`], where Q is `rebase.quiet_secs`. A fresh target
/// (`attempts == 0`, also after every new publish) waits nothing.
pub fn backoff(quiet_secs: u64, attempts: u64) -> Duration {
    if attempts == 0 {
        return Duration::ZERO;
    }
    let shift = (attempts - 1).min(32) as u32;
    let secs = quiet_secs.saturating_mul(1u64 << shift);
    Duration::from_secs(secs).min(BACKOFF_CAP)
}

/// What one catch-up pass did with one row.
// One short-lived value per row per pass; boxing the report buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatchUp {
    /// Its backoff has not passed yet.
    NotDue,
    /// It follows main, and nobody uses its session ([`Pace::in_use`]): the move
    /// waits until somebody does.
    Idle,
    /// `publish_unfinished` and not on the tracking ref yet (rule 5).
    Unpushed,
    /// Stale (§1.6): the row's target was dropped with this reason
    /// (`stale_base`, `already_based`, `stale_target`).
    Dropped(String),
    /// Gave way to more urgent work before anything moved ([`Pace::turn`]).
    /// The row stays as it was: this is no attempt, and no backoff follows.
    Yielded,
    /// Attempted under `Auto`.
    Attempted(RebaseReport),
}

/// How the daemon paces T2 beside its other work. `()` has no other work.
pub trait Pace {
    /// Runs `f`, the turn of `row`, with the flag that makes its attempt give
    /// way: up before the attempt, none is made; up during it, a move that has
    /// not reached its swap is taken back, and one that has runs on to its
    /// record. Without a call of `f` the whole turn gives way. The move is
    /// `needed` if `publish` and `sync` refuse the checkout until it is made.
    fn turn(&self, _row: &RebasePending, _needed: bool, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
        f(&Arc::default());
    }

    /// Whether anybody works in session `s`. One that nobody uses follows main
    /// only once somebody does.
    fn in_use(&self, _s: &SessionId) -> bool {
        true
    }
}

impl Pace for () {}

/// Whether a publish of `s` is running: the store's `publishing` flag
/// (daemon.md §3), set from `record_publish` to the publish's close, across
/// its lock-free gap before its own post-publish rebase.
pub fn publishing(store: &Store, s: &SessionId) -> Result<bool> {
    Ok(store.open_publishes()?.iter().any(|r| {
        r.phase == PublishPhase::Running && r.group.batches.iter().any(|b| &b.session == s)
    }))
}

/// §1.6 staleness, read-only: why the row's target is no longer worth an
/// attempt, if it is not.
fn stale(
    ctx: &Ctx,
    row: &RebasePending,
    head: &CommitOid,
) -> Result<Option<(&'static str, Value)>> {
    let ws = crate::rebase::workspace(ctx, &row.session)?;
    if ws.base.tree.as_str() != row.from_tree || ws.base.deps.as_str() != row.from_deps {
        let d = json!({ "base": ws.base.tree.as_str(), "deps": ws.base.deps.as_str(), "from": row.from_tree });
        return Ok(Some(("stale_base", d)));
    }
    if ctx.git.is_ancestor(head, &ws.head).unwrap_or(false)
        && row.to_deps.as_ref().is_none_or(|d| *d == ws.base.deps)
    {
        return Ok(Some((
            "already_based",
            json!({ "head": head.as_str(), "base_head": ws.head.as_str() }),
        )));
    }
    if !reachable(Scope::of(ctx), head) {
        return Ok(Some(("stale_target", json!({ "head": head.as_str() }))));
    }
    if row.source == PendingSource::Main && !ctx.git.is_ancestor(&ws.head, head)? {
        return Ok(Some((
            "base_ahead",
            json!({"head":head,"base_head":ws.head}),
        )));
    }
    Ok(None)
}

/// One T2 attempt of `row` (§1.6): `Auto`, the locks taken without
/// waiting (`ctx.locks` must be a non-waiting form), and under them the
/// re-checks: the row's rev and target unchanged, no running publish of the
/// session, the workspace still on the row's `from`, the target reachable.
/// Lifecycle Active is G0, run again under the locks by `Auto`. A `Busy`
/// (a lock, the base build) defers the row with reason `busy`. It records
/// nothing if the attempt was ended by `stop`, or if a request was there first:
/// that is no reason to put the session off.
fn attempt_t2(
    ctx: &Ctx,
    row: &RebasePending,
    head: &CommitOid,
    tree: TreeOid,
    stop: &Arc<AtomicBool>,
) -> Result<CatchUp> {
    let s = &row.session;
    let sc = Scope::of(ctx);
    let recheck = |old: &BaseGen| -> Result<Option<RebaseReport>> {
        let cur = ctx.store.rebase_pending_of(s, ctx.repo)?;
        if cur.as_ref().map(|r| (r.rev, r.head.as_deref())) != Some((row.rev, Some(head.as_str())))
        {
            return Ok(Some(deferred("state", json!({ "row_changed": true }))));
        }
        if publishing(ctx.store, s)? {
            return Ok(Some(deferred("busy", json!({ "publishing": true }))));
        }
        if old.tree.as_str() != row.from_tree || old.deps.as_str() != row.from_deps {
            return Ok(Some(deferred("state", json!({ "base_changed": true }))));
        }
        if !reachable(sc, head) {
            return Ok(Some(deferred(
                "state",
                json!({ "unreachable": head.as_str() }),
            )));
        }
        Ok(None)
    };
    let deps = crate::rebase::workspace_base(ctx, s)?.deps;
    let g = BaseGen {
        repo: ctx.repo.clone(),
        tree,
        deps,
    };
    let at = Attempt {
        consume: Some(row.rev),
        recheck: Some(&recheck),
        stop: Some(stop),
    };
    let r = match crate::rebase::defer_fenced(crate::rebase::rebase_one_with(
        ctx,
        s,
        &g,
        head,
        MovePolicy::Auto,
        at,
    )) {
        Ok(r) => r,
        Err(e) if e.code == Code::Busy => deferred(
            "busy",
            json!({ "message": e.message, "detail": e.detail.unwrap_or(Value::Null) }),
        ),
        Err(e) => return Err(e),
    };
    if let RebaseReport::Deferred { reason, detail, .. } = &r
        && reason == "busy"
        && (stop.load(Ordering::SeqCst) || by_a_request(detail))
    {
        return Ok(CatchUp::Yielded);
    }
    note_outcome(ctx, row, &r);
    if matches!(r, RebaseReport::Moved { .. }) {
        crate::rebase::observe_after(ctx, s, &g, head);
    }
    Ok(CatchUp::Attempted(r))
}

/// What kept a move `busy` is a request: it holds the lock, or it publishes the
/// session.
fn by_a_request(busy: &Value) -> bool {
    busy["publishing"] == true || busy["detail"]["holder_origin"] == "request"
}

/// T2 (§1.6) for `ctx.repo` at `now`: first, as its own short step under
/// the repo write lock taken without waiting, every row is reconstructed
/// (rule 4; `Busy` → the whole repo is skipped this pass, `Err`); the lock
/// is released before any session queue is taken. Then each row with a
/// committed target, one session at a time: after backoff or a change
/// to a blocking conflict in an idle workspace;
/// `publish_unfinished` only once pushed (a repo that does not push:
/// at once); dropped when stale; else attempted under `Auto`. A session that
/// nobody uses does not follow main: its row waits ([`leave`]).
/// `ctx.locks` must not wait ([`PublishLocks::waits`](crate::PublishLocks::waits)
/// `false`): T2 never queues in front of a request.
pub fn catch_up(ctx: &Ctx, now: SystemTime) -> Result<Vec<(SessionId, Result<CatchUp>)>> {
    catch_up_with_preview(ctx, now, &(), |_| {})
}

/// The daemon can warm advisory data after enrolment/retarget, outside
/// the repo lock and before any move, including for rows still in backoff.
/// `pace` lets each row's move give way to work a user waits for.
pub fn catch_up_with_preview(
    ctx: &Ctx,
    now: SystemTime,
    pace: &dyn Pace,
    preview: impl FnOnce(&crate::main_follow::PreparedMain),
) -> Result<Vec<(SessionId, Result<CatchUp>)>> {
    let sc = Scope::of(ctx);
    let prepared = crate::main_follow::prepare(ctx.deps)?;
    ctx.locks.with_repo(ctx.repo, &mut || {
        reconstruct(sc)?;
        if let Some(p) = &prepared {
            crate::main_follow::reconcile_locked(ctx.deps, p)?;
        }
        crate::main_follow::settle_auto(ctx.deps)
    })??;
    if let Some(p) = prepared {
        preview(&p);
    }
    let mut rows: Vec<RebasePending> = ctx
        .store
        .rebase_pending(None)?
        .into_iter()
        .filter(|r| r.repo == *ctx.repo && r.head.is_some())
        .collect();
    // Requests can be refused until one of these is made.
    rows.sort_by_key(|r| r.source != PendingSource::Replay);
    let waits = |r: &RebasePending| r.source == PendingSource::Main && !pace.in_use(&r.session);
    let (left, rows): (Vec<_>, Vec<_>) = rows.into_iter().partition(waits);
    let mut out = leave(ctx, left, pace);
    for row in rows {
        // The moves before this one may have taken an hour.
        let mut done = Ok(CatchUp::Idle);
        if !waits(&row) {
            done = Ok(CatchUp::Yielded);
            let needed = is_needed(ctx, &row);
            pace.turn(&row, needed, &mut |stop| {
                done = catch_up_row(ctx, &row, needed, now, stop);
            });
        }
        out.push((row.session, done));
    }
    Ok(out)
}

/// A push replaced the commit that the row's checkout is based on, so `publish`
/// and `sync` refuse that checkout until it is on the copy. If it cannot be told
/// whether they do, they may.
fn is_needed(ctx: &Ctx, row: &RebasePending) -> bool {
    row.source == PendingSource::Replay
        && crate::gate::is_off_main(ctx, &row.session).unwrap_or(true)
}

/// What to do about a refusal of the commit that a checkout is based on, if a
/// push has replaced that commit. Nobody has to recover anything then: the pass
/// moves the checkout to the copy. But not before that is where it has to be
/// ([`needs_push`]), and not if something is in the way that no wait removes.
/// Then `sync` can do it, once a person has approved that it leaves the replaced
/// commit, and if it gets to the copy at all.
pub fn replay_fix(sc: Scope, cfg: &RepoConfig, session: &SessionId) -> Result<Option<String>> {
    let row = sc.store.rebase_pending_of(session, sc.repo)?;
    let Some(row) = row.filter(|r| r.source == PendingSource::Replay) else {
        return Ok(None);
    };
    let repo = sc.repo;
    let copy = row.head.as_deref().and_then(oid);
    if copy.as_ref().is_some_and(|c| needs_push(sc, cfg, &row, c)) {
        return Ok(Some(format!(
            "ask the human to run git-strata push {repo}: a push replaced this commit, and the daemon moves {session}:{repo} to the copy only once that is on origin; rerun the same command after the push"
        )));
    }
    let syncs = match (copy, strata_deps::main_tip(cfg, sc.git)?) {
        (Some(copy), Some(tip)) if cfg.follow_main() => sc.git.is_ancestor(&copy, &tip)?,
        _ => false,
    };
    let fix = if syncs {
        fix_by_sync(&row, cfg.rebase.quiet_secs)
    } else {
        fix_by_waiting(&row, cfg.rebase.quiet_secs)
    };
    Ok(Some(fix))
}

/// [`replay_fix`] where `sync` goes to a commit that has the copy in it.
fn fix_by_sync(row: &RebasePending, quiet: u64) -> String {
    let (session, repo) = (&row.session, &row.repo);
    let sync = strata_session::cwd::sync_command(session.as_str(), repo, &[]);
    let approve = format!("ask the human to approve {sync} --accept-diverged");
    let safe = "main has the copy, with all of the replaced commit, so that sync drops nothing. If it reports conflicts, resolve them with --accept-diverged in that call too";
    let why = match row.reason.as_str() {
        "conflicts" => format!(
            "the session changed what main has changed too (git-strata sync --check --session {session} names the files)"
        ),
        "deps_changed" => "the copy has other dependencies".to_owned(),
        _ => {
            let wait = fix_by_waiting(row, quiet);
            return format!(
                "{wait}. If that does not help after three tries, or if a program has to stay in there, such as the agent itself, {approve}: {safe}"
            );
        }
    };
    format!(
        "{approve}: a push replaced this commit, and the daemon does not move {session}:{repo} to the copy, because {why}; {safe}. Then rerun the same command"
    )
}

/// [`replay_fix`] where only the daemon gets the checkout to the copy.
fn fix_by_waiting(row: &RebasePending, quiet: u64) -> String {
    let (session, repo) = (&row.session, &row.repo);
    let copy = row.head.as_deref().unwrap_or("COPY");
    let until = match row.reason.as_str() {
        "conflicts" => format!(
            "the files that main has changed too (git-strata sync --check --session {session} names them) are as in the copy. Save your version of them elsewhere, take the copy's (git show {copy}:PATH), leave the workspace alone until it has moved, make your changes again"
        ),
        "deps_changed" => "a person has set rebase.deps_changed to \"move_source\" for the repo, because the copy has other dependencies. After that leave the workspace alone for a few minutes".to_owned(),
        _ => format!(
            "nothing was written in that workspace for {quiet} s and no shell or program is in it. Leave it alone for a few minutes"
        ),
    };
    format!(
        "wait: a push replaced this commit, and the daemon moves {session}:{repo} to the copy by itself, once {until}, then rerun the same command (git-strata sync --check --session {session} says what the move waits for)"
    )
}

/// The rows of sessions that nobody uses. Their moves wait for the next use
/// ([`SESSION_IDLE`]), which is written for all of them at once: there can be
/// a row for every session.
///
/// Only a move after main waits. One to the session's own publish, or to the
/// copy of a commit that a push replaced, is the rest of what a user asked for:
/// until the latter is made, `publish` and `sync` refuse the session.
fn leave(
    ctx: &Ctx,
    rows: Vec<RebasePending>,
    pace: &dyn Pace,
) -> Vec<(SessionId, Result<CatchUp>)> {
    let mut changes = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        let done = leave_row(ctx, &row);
        if matches!(done, Ok(CatchUp::Idle)) && !settled(&row) {
            let (rev, attempts) = (row.rev, row.attempts);
            let idle = PendingChange::Idle { rev, attempts };
            changes.push((row.session.clone(), idle));
        }
        out.push((row.session, done));
    }
    let written = ctx
        .store
        .change_pending(ctx.repo, &changes, SystemTime::now());
    if let Err(e) = written {
        tracing::warn!(repo = %ctx.repo, error = %e.message, "rebase_pending: the moves of unused sessions could not be put off");
    }
    // One that was used just now found no row that waits.
    for (session, _) in changes.iter().filter(|(s, _)| pace.in_use(s)) {
        if let Err(e) = ctx.store.end_idle(session, SystemTime::now()) {
            warn("end_idle", session, &e);
        }
    }
    out
}

/// Nothing changes for `row` until its session is used: it waits for that
/// already, or for somebody who settles the conflict with main in there.
fn settled(row: &RebasePending) -> bool {
    matches!(row.reason.as_str(), SESSION_IDLE | "conflicts")
}

fn leave_row(ctx: &Ctx, row: &RebasePending) -> Result<CatchUp> {
    let Some(head) = row.head.as_deref().and_then(oid) else {
        return Ok(CatchUp::NotDue);
    };
    // Without a move of its own there is nothing new to ask git about it.
    let base = crate::rebase::workspace_base(ctx, &row.session)?;
    let moved = base.tree.as_str() != row.from_tree || base.deps.as_str() != row.from_deps;
    if settled(row) && !moved {
        return Ok(CatchUp::Idle);
    }
    Ok(drop_stale(ctx, row, &head)?.unwrap_or(CatchUp::Idle))
}

/// Drops the target of a row that is no longer worth a move.
fn drop_stale(ctx: &Ctx, row: &RebasePending, head: &CommitOid) -> Result<Option<CatchUp>> {
    let Some((why, detail)) = stale(ctx, row, head)? else {
        return Ok(None);
    };
    tracing::warn!(session = %row.session, repo = %ctx.repo, head = %head, why, "rebase_pending: stale target dropped");
    ctx.store.discard_pending_target(
        &row.session,
        ctx.repo,
        row.rev,
        why,
        &detail,
        SystemTime::now(),
    )?;
    Ok(Some(CatchUp::Dropped(why.to_owned())))
}

/// Do not spend an early attempt on a busy workspace. The saved inputs
/// stay in place until a new projection, so the first idle pass can retry.
/// This is just a scheduling hint. The attempt still runs all move gates.
fn early_retry(
    ctx: &Ctx,
    row: &RebasePending,
    tree: &TreeOid,
    stop: &Arc<AtomicBool>,
) -> Result<bool> {
    let Some(inputs) = strata_session::conflict_retry::Inputs::for_pending(row) else {
        return Ok(false);
    };
    let ws = crate::rebase::workspace(ctx, &row.session)?;
    if !inputs.changed(ctx.git, &ws.path, tree)? {
        return Ok(false);
    }
    let scope = strata_session::activity_scope(ctx.cfg, ctx.git, ctx.store, &ws)?;
    let quiet = Duration::from_secs(ctx.cfg.rebase.quiet_secs);
    let skip = &ctx.cfg.rebase.quiet_skip;
    let idle = strata_apfs::with_walk_stop(stop.clone(), || {
        strata_session::idle_activity_scoped(&ws.path, quiet, &scope, skip)
    });
    Ok(idle?.is_ok())
}

fn catch_up_row(
    ctx: &Ctx,
    row: &RebasePending,
    needed: bool,
    now: SystemTime,
    stop: &Arc<AtomicBool>,
) -> Result<CatchUp> {
    let (Some(head), Some(tree)) = (row.head.as_deref().and_then(oid), row.tree.as_deref()) else {
        return Ok(CatchUp::NotDue);
    };
    let Ok(tree) = TreeOid::try_from(tree.to_string()) else {
        return Ok(CatchUp::NotDue);
    };
    // A move that waits for forks is not attempted, but its row still goes once
    // there is nothing left to move to.
    let held = ctx.store.fixed_bases()?.holds(row);
    // Requests are refused until a needed move is made, so its wait does not grow.
    // Against a conflict no try helps, until `early_retry` sees that it has changed.
    let attempts = if needed && row.reason != "conflicts" {
        row.attempts.min(1)
    } else {
        row.attempts
    };
    let wait = backoff(ctx.cfg.rebase.quiet_secs, attempts);
    let waits = !held && now < row.last_at + wait;
    if waits && !early_retry(ctx, row, &tree, stop).unwrap_or(false) {
        return Ok(CatchUp::NotDue);
    }
    if !held && needs_push(Scope::of(ctx), ctx.cfg, row, &head) {
        return Ok(CatchUp::Unpushed);
    }
    if let Some(dropped) = drop_stale(ctx, row, &head)? {
        return Ok(dropped);
    }
    if held {
        return Ok(CatchUp::NotDue);
    }
    // A publish of the session moves it too, and may take long: do not even begin.
    if stop.load(Ordering::SeqCst) || publishing(ctx.store, &row.session)? {
        return Ok(CatchUp::Yielded);
    }
    attempt_t2(ctx, row, &head, tree, stop)
}

/// Rule 5: `row`'s committed target `head` is not on the tracking ref yet
/// while it must be. The requirement is the row's `unpushed` flag, which
/// deferrals never clear (the transient `reason` is checked as well).
fn needs_push(sc: Scope, cfg: &RepoConfig, row: &RebasePending, head: &CommitOid) -> bool {
    (row.unpushed || row.reason == "publish_unfinished") && cfg.publish.push && !pushed(sc, head)
}

/// Records a non-move outcome of an attempt of `row` (rule 6).
pub(crate) fn note_outcome(ctx: &Ctx, row: &RebasePending, r: &RebaseReport) {
    let publish = row
        .detail
        .as_ref()
        .and_then(|d| d.get("publish"))
        .cloned()
        .unwrap_or(Value::Null);
    let (reason, mut detail) = match r {
        RebaseReport::Moved { .. } => return,
        RebaseReport::Deferred { reason, detail, .. } => (reason.clone(), detail.clone()),
        RebaseReport::OpenFiles { detail } => ("open_files".to_owned(), detail.clone()),
        RebaseReport::Waiting { proposal } => (
            "deps_changed".to_owned(),
            json!({ "proposal": proposal.id.to_string() }),
        ),
    };
    if !detail.is_object() {
        detail = json!({ "detail": detail });
    }
    if matches!(reason.as_str(), "recent_writes" | "open_files") {
        strata_session::conflict_retry::carry(row, &mut detail);
    }
    detail["publish"] = publish;
    if let Err(e) = ctx.store.defer_pending(
        &row.session,
        ctx.repo,
        row.rev,
        &reason,
        &detail,
        SystemTime::now(),
    ) {
        warn("defer_pending", &row.session, &e);
    }
}
