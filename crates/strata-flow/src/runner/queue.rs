//! Taking the flow lock: one attempt, or a place in the daemon's FIFO queue
//! for it (`--queue`).
//!
//! The daemon keeps the queue in memory only. Every poll repeats since when
//! the run has been waiting, so the waiters find their order again after a
//! restart. While the daemon is away they go on polling: only cancel, an
//! interrupt, the flow's cutoff or a refusal ends the wait without the lock.

use std::time::Duration;

use strata_handoff::{HandoffFile, Layout, io_error};
use strata_types::{Code, StrataError};

use super::{LockRequest, QueueStatus, Runner};
use crate::cutoff::{Cutoff, CutoffCheck, check_cutoff};
use crate::envelope::StepError;
use crate::run::{LockRecord, LockScope, LockState, Queue, RunFile, RunLock, TransitionInfo};
use crate::{Reason, Result, RunState};

/// How often the run at the head of the queue asks for the lock.
const HEAD_POLL: Duration = Duration::from_millis(250);
/// How often a run whose turn has not come says that it still waits. The
/// daemon drops it after 60 s without a poll.
const WAIT_POLL: Duration = Duration::from_secs(2);
/// The longest pause between two polls while the daemon is away. A restarted
/// daemon promotes nobody for its first 10 s, so every waiter is back by then.
const AWAY_POLL: Duration = Duration::from_secs(5);

impl Runner<'_, '_> {
    /// Take the flow lock the way `flow run` asked for it, then enter
    /// `running`. `false` once the run stopped instead.
    pub(super) fn take_flow_lock(&mut self) -> Result<bool> {
        if let (Some(name), Some(queue)) = (&self.flow.lock, self.file().queue) {
            return self.wait_in_queue(name, queue);
        }
        if !self.acquire_flow_lock()? {
            return Ok(false);
        }
        self.enter_running()?;
        Ok(true)
    }

    fn wait_in_queue(&mut self, name: &str, queue: Queue) -> Result<bool> {
        let run_id = self.run_id().clone();
        let request = LockRequest {
            name,
            scope: LockScope::Flow,
            run_id: &run_id,
            flow: &self.flow.name,
            step: None,
        };
        let mut away = HEAD_POLL;
        let mut noted = None;
        loop {
            if self.stop_queued(name)? {
                return Ok(false);
            }
            let refused = match self.engine.locks.enqueue(&request, queue) {
                Ok(status) => {
                    away = HEAD_POLL;
                    let lapsed = lapsed_step(&self.context.layout, &status);
                    if !status.can_claim || lapsed.is_some() {
                        if let Some(pgid) = lapsed.filter(|&pgid| noted != Some(pgid)) {
                            eprintln!(
                                "flow {run_id}: a run lost lock {name} while its step was \
                                 running; waiting for process group {pgid} to exit"
                            );
                            noted = Some(pgid);
                        }
                        self.pause(next_poll(&status));
                        continue;
                    }
                    match self.engine.locks.acquire(&request) {
                        Ok(lease_id) => {
                            self.enter_running_with(name, lease_id)?;
                            return Ok(true);
                        }
                        // Its turn can pass between the two calls. The queue
                        // knows what to wait for now.
                        Err(e) if e.code == Code::Busy => {
                            self.pause(HEAD_POLL);
                            continue;
                        }
                        Err(e) => e,
                    }
                }
                Err(e) => e,
            };
            if !daemon_away(&refused) {
                let _ = self.engine.locks.dequeue(name, &run_id);
                self.park_lock_refused(name, &refused)?;
                return Ok(false);
            }
            // Without its files the run cannot be canceled, and this wait
            // might never end.
            std::fs::metadata(self.context.layout.run_json()).map_err(io_error)?;
            self.pause(away);
            away = (away * 2).min(AWAY_POLL);
        }
    }

    /// Cancel, interrupt and cutoff, in that order; `true` once stopped.
    fn stop_queued(&mut self, name: &str) -> Result<bool> {
        let interrupted = self.interrupted();
        if !interrupted && !self.past_cutoff() {
            return Ok(false);
        }
        let run_id = self.run_id().clone();
        let _ = self.engine.locks.dequeue(name, &run_id);
        if interrupted {
            self.park(Reason::Interrupted, None, |_| {})?;
            return Ok(true);
        }
        let cutoff = self.flow.cutoff.as_deref().unwrap_or_default();
        let quiet = self.resumed.is_some_and(Reason::is_cutoff);
        let info = self.stop_info(
            None,
            format!("cutoff {cutoff} passed while queued for lock `{name}`"),
            self.resume_action(),
        );
        self.stop(
            RunState::Parked,
            Some(Reason::CutoffWhileQueued),
            quiet,
            info,
            None,
            |_| {},
        )?;
        Ok(true)
    }

    fn past_cutoff(&self) -> bool {
        let clock = self.engine.clock;
        let cutoff = self.flow.cutoff.as_deref().and_then(Cutoff::parse);
        match (cutoff, clock.local(clock.now())) {
            (Some(cutoff), Ok(now)) => {
                check_cutoff(cutoff, &now, self.file().day_anchor) != CutoffCheck::Open
            }
            _ => false,
        }
    }

    fn enter_running_with(&mut self, name: &str, lease_id: Option<String>) -> Result<()> {
        self.store.transition(
            self.engine.clock,
            RunState::Running,
            None,
            TransitionInfo::default(),
            false,
            |file| {
                file.locks.retain(|l| l.scope != LockScope::Flow);
                file.locks.push(LockRecord {
                    name: name.to_owned(),
                    scope: LockScope::Flow,
                    lease_id,
                    state: LockState::Active,
                });
            },
        )?;
        Ok(())
    }
}

fn next_poll(status: &QueueStatus) -> Duration {
    match status.ready_in_ms {
        // Its turn, once the lock has settled.
        Some(ms) => Duration::from_millis(ms).clamp(HEAD_POLL, WAIT_POLL),
        None if status.position <= 1 => HEAD_POLL,
        None => WAIT_POLL,
    }
}

/// The daemon is down, starting, stopping or being replaced, or its reply was
/// lost. None of that is about the queue, and a poll can be repeated.
fn daemon_away(error: &StrataError) -> bool {
    matches!(
        StepError::of_error(error).reason.as_deref(),
        Some(
            "daemon_down"
                | "starting"
                | "store_unavailable"
                | "draining"
                | "upgrading"
                | "shutting_down"
                | "socket_closed"
                | "client_timeout"
                | "too_many_open_files"
        )
    )
}

/// The lock is free because its last lease expired without a release: that
/// runner died, or was stopped. Its step has a process group of its own and
/// can still be running; this is that group.
fn lapsed_step(layout: &Layout, status: &QueueStatus) -> Option<i32> {
    let run_id = status.lapsed_run.clone()?;
    let root = layout.run_dir().parent()?.parent()?;
    let run = Layout::new(root, run_id);
    let file = RunFile::read(&run.run_json()).ok()?;
    RunLock::live_step(&run, &file)
}
