//! Ending a run for good: `flow cancel`, seen by the run's runner or applied
//! to a run without one. The run gives up its locks with this, so it first
//! waits for, or is refused by, a step that is still running.

use serde_json::json;
use strata_handoff::StepStatus;
use strata_types::{Code, StrataError};

use super::{Context, Engine, Runner, check_step_count};
use crate::envelope::StepError;
use crate::run::{
    ActionRequired, LockState, RunFile, RunLock, RunStore, TransitionInfo, timestamp,
};
use crate::{Flow, Reason, Result, RunState};

/// `flow cancel` of a run without a runner. Refused, with nothing written,
/// while the step its last runner left behind still runs
/// (`flow_step_still_running`) and while a suspended lock cannot be released:
/// only the lease ID in `run.json` can free that one before its hold ends.
pub fn cancel_offline(engine: &mut Engine<'_>, context: &Context, flow: &Flow) -> Result<RunFile> {
    check_step_count(flow)?;
    let lock = RunLock::patiently(|| RunLock::hold(&context.layout))?;
    let store = RunStore::open(&context.layout, &lock)?;
    let file = store.file();
    if file.state.is_terminal() {
        return Err(
            StrataError::new(Code::InvalidInput, "the flow run has already finished").with_detail(
                json!({"reason": "flow_finished", "run_id": file.run_id, "state": file.state}),
            ),
        );
    }
    let mut runner = Runner::new(engine, context, flow, store, lock);
    runner.refuse_live_step()?;
    runner.release_suspended()?;
    runner.cancel(None, |file| {
        file.locks.retain(|l| l.state != LockState::Suspended);
    })?;
    Ok(runner.store.file().clone())
}

/// `Busy` / `flow_step_still_running`: the run stopped, but process group
/// `pgid` of the step it stopped in did not.
pub fn step_still_running(file: &RunFile, pgid: i32) -> StrataError {
    StrataError::new(
        Code::Busy,
        "the interrupted step's process group is still running",
    )
    .with_detail(json!({
        "reason": "flow_step_still_running", "run_id": file.run_id,
        "step": file.cursor.name, "pgid": pgid, "retry_safe": false,
    }))
}

impl Runner<'_, '_> {
    pub(super) fn refuse_live_step(&self) -> Result<()> {
        match self.lock.step_left(self.file()) {
            Some(pgid) => Err(step_still_running(self.file(), pgid)),
            None => Ok(()),
        }
    }

    fn release_suspended(&mut self) -> Result<()> {
        let locks = self.store.file().locks.iter();
        for lock in locks.filter(|l| l.state == LockState::Suspended) {
            let released = self
                .engine
                .locks
                .release(&lock.name, lock.lease_id.as_deref());
            if let Err(e) = released
                && StepError::of_error(&e).reason.as_deref() != Some("flow_lock_lost")
            {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Nothing of the run may be running any more.
    pub(super) fn cancel(
        &mut self,
        index: Option<u8>,
        change: impl FnOnce(&mut RunFile),
    ) -> Result<()> {
        let info = TransitionInfo {
            action: None,
            ..self.stop_info(
                index,
                "the flow run was canceled".into(),
                ActionRequired::default(),
            )
        };
        let now = timestamp(self.engine.clock.now());
        self.stop(
            RunState::Canceled,
            Some(Reason::Canceled),
            false,
            info,
            None,
            |file| {
                change(file);
                // The step it stopped in will not run again.
                let at = file.cursor.step;
                if let Some(step) = file
                    .steps
                    .iter_mut()
                    .find(|r| r.index == at && r.status == StepStatus::Pending)
                {
                    step.status = StepStatus::Failed;
                    step.reason.get_or_insert_with(|| "canceled".into());
                    step.ended.get_or_insert(now);
                }
            },
        )
    }
}
