//! Opt-in proposal scans. Only the notification worker advances cursors;
//! neither store reads nor queueing run on a handler's thread.

use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime};

use strata_deps::ProposalState;
use strata_notify::{ActionRequired, EventFields};
use strata_types::{Config, RepoName};

use super::{Core, Notifier, Source, subscribed};

const EVENT: &str = "deps.proposal_created";

fn enabled(config: &Config) -> bool {
    config.webhooks.values().any(|hook| subscribed(hook, EVENT))
}

impl Notifier {
    pub(crate) fn proposals_reloaded(&self, config: &Config) {
        // A POST can span several reloads. Coalesce wakeups but never lose
        // an intervening opt-out, even if the latest catalog is enabled.
        if !enabled(config) {
            self.proposals_paused.store(true, Ordering::Release);
        }
        self.hint_proposals();
        self.lifecycle_reloaded(config);
    }
}

#[derive(Default)]
pub(super) struct Scanner {
    last: Option<Instant>,
    lifecycle: super::lifecycle::Scanner,
}

impl Scanner {
    pub(super) fn poll(&mut self, core: &Core, stop: &dyn Fn() -> bool, now: Instant) {
        let notify = &core.notify;
        // Take the hint *before* scanning. A change racing a store snapshot
        // will leave another hint for the next delivery iteration.
        let hinted = notify.proposals_due.swap(false, Ordering::AcqRel);
        self.lifecycle.poll(core, stop, hinted, now);
        if !hinted
            && self
                .last
                .is_some_and(|at| now.duration_since(at) < core.opts.catch_up_every)
        {
            return;
        }
        let first = self.last.replace(now).is_none();
        let paused = notify.proposals_paused.swap(false, Ordering::AcqRel);
        let config = &core.catalog.current().config;
        let active = enabled(config);
        if !active && ((!first && !paused) || !notify.lock().has_cursors()) {
            return;
        }
        let retry = || {
            if paused || !active {
                notify.proposals_paused.store(true, Ordering::Release);
            }
            notify.hint_proposals();
        };
        let Some(pass) = core.drain.background("webhook_proposals") else {
            retry();
            return;
        };
        if notify.lock().unavailable {
            return;
        }
        for repo in config.repos.keys() {
            if stop() || pass.should_yield() {
                retry();
                break;
            }
            if let Err(result) = scan_repo(core, config, repo, active, paused) {
                // Never expose store diagnostics, payloads or config values.
                tracing::warn!(result);
            }
        }
    }
}

fn scan_repo(
    core: &Core,
    config: &Config,
    repo: &RepoName,
    active: bool,
    paused: bool,
) -> Result<(), &'static str> {
    let notify = &core.notify;
    let key = format!("deps:{repo}");
    let pause_key = format!("{key}:paused");
    let save = |key, value| {
        notify
            .lock()
            .set_cursor(key, value, notify.now())
            .map_err(|_| "webhook_cursor_write_failed")
    };
    let cursor = notify.lock().cursor(&key);
    // No proposal reads while opted out. Remember the opt-out even across
    // restart so the next subscriber doesn't receive the intervening gap.
    if (!active || paused) && cursor.is_some() {
        save(&pause_key, 1)?;
    }
    if !active {
        return Ok(());
    }
    let resuming = notify.lock().cursor(&pause_key) == Some(1);
    let Some(cursor) = cursor.filter(|_| !resuming) else {
        // Closed rows and pre-existing drafts are history too. Store IDs
        // start at one, so a durable zero distinguishes an empty first scan.
        let history = core
            .store
            .proposals(Some(repo), false)
            .map_err(|_| "webhook_proposal_read_failed")?;
        let max = history.iter().map(|p| p.id.get()).max().unwrap_or(0);
        save(&key, max.max(cursor.unwrap_or(0)))?;
        if resuming {
            save(&pause_key, 0)?;
        }
        return Ok(());
    };

    let open = strata_deps::open_proposals(&core.store, Some(repo))
        .map_err(|_| "webhook_proposal_read_failed")?;
    // The store has at most one Pending row per repo. A draft with a lower
    // ID can still be promoted and supersede it. Keep the main cursor below
    // that draft and remember the one handled Pending ID independently of
    // the 24-hour delivery dedup window. Closed rows never reopen.
    let Some(pending) = open
        .iter()
        .find(|p| p.state == ProposalState::Pending && p.id.get() > cursor)
    else {
        return Ok(());
    };
    let id = pending.id.get();
    let ahead = format!("{key}:pending");
    if notify.lock().cursor(&ahead) != Some(id) {
        let fields = fields(repo, id, notify.now());
        notify
            .emit(config, Source::Daemon, &fields, &[])
            .map_err(|_| "webhook_proposal_emit_failed")?;
    }
    // Only advance after durable admission (or a terminal queue policy
    // decision, including dropped and rate_limited).
    let earlier_draft = open.iter().any(|p| {
        p.state == ProposalState::AwaitingPublish && cursor < p.id.get() && p.id.get() < id
    });
    save(if earlier_draft { &ahead } else { &key }, id)
}

fn fields(repo: &RepoName, id: u64, timestamp: SystemTime) -> EventFields {
    // RepoName is nonempty ASCII in the event ID alphabet. Preserve the
    // entire store-global proposal number even for very long repo names.
    let suffix = format!("-{id}");
    let len = repo.as_str().len().min(64 - "deps-".len() - suffix.len());
    EventFields {
        event: EVENT.into(),
        event_id: format!("deps-{}{suffix}", &repo.as_str()[..len]),
        timestamp,
        run_id: None,
        flow: None,
        session: None,
        ticket: None,
        step: None,
        status: None,
        reason: None,
        action_required: Some(ActionRequired {
            gate: Some("deps_approve".into()),
            command: Some(format!("git-strata deps approve {id}")),
            ..Default::default()
        }),
        verdict: None,
        handoff_manifest: None,
        summary: Some(format!(
            "{repo}: dependency proposal {id} is pending approval"
        )),
        diagnostics: None,
        proposal: None,
    }
}
