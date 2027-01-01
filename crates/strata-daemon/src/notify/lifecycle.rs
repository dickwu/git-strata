//! Opt-in proposal lifecycle scans for the terminal transitions. Like the
//! created scan, only the notification worker reads proposals or queues.
//!
//! The store (schema v7) has no separate approved or rejected status: a
//! proposal leaves Pending for Applied or Superseded. So:
//! - applied: the proposal is Applied. An automatic apply (sync.deps = apply)
//!   records its decision in deps_auto; any other Applied row was applied by
//!   deps approve, or by confirm mode when no session was left to move.
//! - approved: Applied without an automatic decision. The store keeps no
//!   approval record: when the automatic path finishes what an approval
//!   left Pending, only applied is sent.
//! - rejected: Superseded (replaced by a newer proposal, D10) after it was
//!   Pending. Nobody was asked to approve a draft, so one superseded before
//!   that is only recorded.
//!
//! Upgrade safety: each repo keeps a durable baseline marker and, per
//! proposal, the terminal state already handled. The first scan of a repo
//! (first boot of this version, a repo added later, or resubscribing after
//! every lifecycle subscriber opted out) records every existing terminal
//! state without emitting. A proposal first seen later without a record was
//! created after the baseline, so its terminal state is a new transition.
//! The record goes once store gc has deleted the proposal: IDs are never
//! reused.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime};

use strata_notify::{EventFields, ProposalNotice};
use strata_store::{DepsAutoState, ProposalRecord, ProposalStatus};
use strata_types::{Config, RepoName, SyncDeps};

use super::{Core, Notifier, Source, subscribed};

pub(super) const APPROVED: &str = "deps.proposal_approved";
pub(super) const REJECTED: &str = "deps.proposal_rejected";
pub(super) const APPLIED: &str = "deps.proposal_applied";
const EVENTS: [&str; 3] = [APPROVED, REJECTED, APPLIED];

const MARK_PREFIX: &str = "deps-life:p:";
const APPLIED_MARK: u64 = 2;
const SUPERSEDED_MARK: u64 = 3;

fn subscribed_any(config: &Config) -> bool {
    config
        .webhooks
        .values()
        .any(|hook| EVENTS.iter().any(|event| subscribed(hook, event)))
}

impl Notifier {
    pub(super) fn lifecycle_reloaded(&self, config: &Config) {
        // Same coalescing rule as the created scan: never lose an opt-out.
        if !subscribed_any(config) {
            self.lifecycle_paused.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
pub(super) struct Scanner {
    last: Option<Instant>,
    paused_seen: bool,
}

/// How the scan of one repo ended.
enum Scan {
    Done,
    /// Nobody subscribes, and the opt-out is on record.
    Paused,
    /// A stop or a drain came first. What is left has no mark yet.
    Yielded,
}

impl Scanner {
    pub(super) fn poll(
        &mut self,
        core: &Core,
        stop: &dyn Fn() -> bool,
        hinted: bool,
        now: Instant,
    ) {
        let notify = &core.notify;
        if !hinted
            && self
                .last
                .is_some_and(|at| now.duration_since(at) < core.opts.catch_up_every)
        {
            return;
        }
        let first = self.last.replace(now).is_none();
        let paused = notify.lifecycle_paused.swap(false, Ordering::AcqRel);
        let config = &core.catalog.current().config;
        let active = subscribed_any(config);
        if !active && !self.paused_seen && ((!first && !paused) || !notify.lock().has_cursors()) {
            return;
        }
        let keep_opt_out = || {
            if paused || !active {
                notify.lifecycle_paused.store(true, Ordering::Release);
            }
        };
        let retry = || {
            keep_opt_out();
            notify.hint_proposals();
        };
        let Some(pass) = core.drain.background("webhook_proposal_lifecycle") else {
            retry();
            return;
        };
        if notify.lock().unavailable {
            keep_opt_out();
            return;
        }
        let yielding = || stop() || pass.should_yield();
        let mut deferred = false;
        for repo in config.repos.keys() {
            match scan_repo(core, config, repo, active, paused, &yielding) {
                Ok(Scan::Done) => {}
                Ok(Scan::Paused) => deferred = true,
                Ok(Scan::Yielded) => {
                    retry();
                    break;
                }
                // Never expose store diagnostics, payloads or config values.
                Err(result) => tracing::warn!(result),
            }
        }
        // An opt-out seen while nobody subscribed stays pending until a
        // subscriber returns, so the gap is baselined rather than replayed.
        self.paused_seen = deferred;
        if active
            && !yielding()
            && let Err(result) = prune(core)
        {
            tracing::warn!(result);
        }
    }
}

fn scan_repo(
    core: &Core,
    config: &Config,
    repo: &RepoName,
    active: bool,
    paused: bool,
    yielding: &dyn Fn() -> bool,
) -> Result<Scan, &'static str> {
    if yielding() {
        return Ok(Scan::Yielded);
    }
    let notify = &core.notify;
    let base = format!("deps-life:{repo}:baseline");
    let pause_key = format!("deps-life:{repo}:paused");
    let save = |key: &str, value| {
        notify
            .lock()
            .set_cursor(key, value, notify.now())
            .map_err(|_| "webhook_cursor_write_failed")
    };
    let cursor = |key: &str| notify.lock().cursor(key);
    let baselined = cursor(&base) == Some(1);
    if !active {
        if baselined && (paused || cursor(&pause_key) != Some(1)) {
            save(&pause_key, 1)?;
        }
        return Ok(if baselined && cursor(&pause_key) == Some(1) {
            Scan::Paused
        } else {
            Scan::Done
        });
    }
    let resuming = paused || cursor(&pause_key) == Some(1);
    let rows = core
        .store
        .proposals(Some(repo), false)
        .map_err(|_| "webhook_proposal_read_failed")?;
    if !baselined || resuming {
        let marks = rows
            .iter()
            .filter_map(|row| Some((mark_key(row), terminal(row)?)));
        notify
            .lock()
            .set_cursors(marks, notify.now())
            .map_err(|_| "webhook_cursor_write_failed")?;
        save(&base, 1)?;
        if cursor(&pause_key) == Some(1) {
            save(&pause_key, 0)?;
        }
        return Ok(Scan::Done);
    }
    let mut mode = None;
    for row in &rows {
        let Some(mark) = terminal(row) else { continue };
        let key = mark_key(row);
        if cursor(&key) == Some(mark) {
            continue;
        }
        if yielding() {
            return Ok(Scan::Yielded);
        }
        let mode = match mode {
            Some(mode) => mode,
            None => {
                // This thread has no admission, so not Core's lookup.
                let m = match core.pins.effective_sync_deps(repo) {
                    SyncDeps::Apply => "apply",
                    SyncDeps::Confirm => "confirm",
                };
                *mode.insert(m)
            }
        };
        for event in events_for(core, row)? {
            if config.webhooks.values().any(|hook| subscribed(hook, event)) {
                let fields = fields(event, row, mode, notify.now());
                notify
                    .emit(config, Source::Daemon, &fields, &[])
                    .map_err(|_| "webhook_proposal_emit_failed")?;
            }
        }
        // Only record after durable admission (or a terminal queue policy
        // decision, including dropped and rate_limited).
        save(&key, mark)?;
    }
    Ok(Scan::Done)
}

/// Drop the marks of deleted proposals. This reads every repo: one that left
/// the config keeps its proposals and may come back.
fn prune(core: &Core) -> Result<(), &'static str> {
    let rows = core
        .store
        .proposals(None, false)
        .map_err(|_| "webhook_proposal_read_failed")?;
    let live: BTreeSet<u64> = rows.iter().map(|row| row.id.get()).collect();
    core.notify.lock().retain_cursors(|key| {
        // A repo named "p" has its own two markers under the same prefix.
        key.strip_prefix(MARK_PREFIX)
            .and_then(|id| id.parse::<u64>().ok())
            .is_none_or(|id| live.contains(&id))
    });
    Ok(())
}

fn mark_key(row: &ProposalRecord) -> String {
    format!("{MARK_PREFIX}{}", row.id.get())
}

fn terminal(row: &ProposalRecord) -> Option<u64> {
    match row.status {
        ProposalStatus::Applied => Some(APPLIED_MARK),
        ProposalStatus::Superseded => Some(SUPERSEDED_MARK),
        ProposalStatus::AwaitingPublish | ProposalStatus::Pending => None,
    }
}

fn events_for(core: &Core, row: &ProposalRecord) -> Result<&'static [&'static str], &'static str> {
    match row.status {
        // Only a draft has no target: a proposal gets one with Pending.
        ProposalStatus::Superseded if row.tree.is_none() => Ok(&[]),
        ProposalStatus::Superseded => Ok(&[REJECTED]),
        ProposalStatus::Applied => {
            let auto = core
                .store
                .deps_auto(row.id)
                .map_err(|_| "webhook_proposal_read_failed")?
                .is_some_and(|a| a.state == DepsAutoState::Applied);
            Ok(if auto {
                &[APPLIED]
            } else {
                &[APPROVED, APPLIED]
            })
        }
        ProposalStatus::AwaitingPublish | ProposalStatus::Pending => Ok(&[]),
    }
}

fn fields(event: &str, row: &ProposalRecord, mode: &str, timestamp: SystemTime) -> EventFields {
    let id = row.id.get();
    let repo = row.repo.as_str();
    let (kind, state) = match event {
        APPROVED => ("approved", "applied"),
        REJECTED => ("rejected", "superseded"),
        _ => ("applied", "applied"),
    };
    // Proposal IDs are store-global; keep the whole number and truncate
    // only a long repo name to stay within the 64-character event ID.
    let suffix = format!("-{id}");
    let prefix = format!("deps-{kind}-");
    let len = repo.len().min(64 - prefix.len() - suffix.len());
    let summary = match event {
        APPROVED => format!("{repo}: dependency proposal {id} was approved"),
        REJECTED => match row.superseded_by {
            Some(by) => format!(
                "{repo}: dependency proposal {id} was superseded by proposal {}",
                by.get()
            ),
            None => format!("{repo}: dependency proposal {id} was superseded"),
        },
        _ => format!("{repo}: dependency proposal {id} was applied"),
    };
    EventFields {
        event: event.into(),
        event_id: format!("{prefix}{}{suffix}", &repo[..len]),
        timestamp,
        run_id: None,
        flow: None,
        session: None,
        ticket: None,
        step: None,
        status: None,
        reason: None,
        action_required: None,
        verdict: None,
        handoff_manifest: None,
        summary: Some(summary),
        diagnostics: None,
        proposal: Some(ProposalNotice {
            proposal_id: id,
            repo: repo.into(),
            state: state.into(),
            mode: mode.into(),
            origin_session: row.origin.as_ref().map(|s| s.as_str().to_owned()),
        }),
    }
}
