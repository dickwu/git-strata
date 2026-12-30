//! Strict publish plans over the wire (daemon.md, "Strict publish plans"):
//! `publish_prepare` records a plan, `publish_execute` delivers it, and
//! `publish_status` says what it holds and how far it got. What a plan pins, and
//! how a run is held to it, is `strata_publish::strict`.
//!
//! An id names a plan and approves nothing: a push that needs a human asks for
//! one in every run.

mod execute;
mod hold;
mod memory;
mod prepare;
mod progress;
mod show;

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use serde_json::json;
use strata_store::no_such_plan;
use strata_types::{Code, PlanId, PublishPlan, StrataError};

use crate::Result;
use crate::startup::Core;

pub(crate) use execute::execute;
pub(crate) use hold::pending;
pub(crate) use prepare::prepare;
pub(crate) use show::status;

fn load(core: &Core, id: &PlanId) -> Result<PublishPlan> {
    let plan = core.store.publish_plan(id)?;
    plan.ok_or_else(|| no_such_plan(id))
}

fn status_command(id: &PlanId) -> String {
    format!("git-strata publish status {id}")
}

/// The plans a request executes right now. A plan has one run at a time: a
/// second caller is refused and starts nothing.
#[derive(Default)]
pub(crate) struct RunningPlans(Mutex<BTreeSet<PlanId>>);

impl RunningPlans {
    fn with<T>(&self, f: impl FnOnce(&mut BTreeSet<PlanId>) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn holds(&self, id: &PlanId) -> bool {
        self.with(|all| all.contains(id))
    }

    fn ids(&self) -> BTreeSet<PlanId> {
        self.with(|all| all.clone())
    }

    /// `id` is running until the returned value is dropped.
    fn begin(&self, id: &PlanId) -> Result<RunningPlan<'_>> {
        if self.with(|all| all.insert(id.clone())) {
            let id = id.clone();
            return Ok(RunningPlan { all: self, id });
        }
        let message = format!("plan {id} is being executed by another call");
        let detail = json!({ "reason": "plan_running", "plan": id, "fix": status_command(id) });
        Err(StrataError::new(Code::Busy, message).with_detail(detail))
    }
}

struct RunningPlan<'a> {
    all: &'a RunningPlans,
    id: PlanId,
}

impl Drop for RunningPlan<'_> {
    fn drop(&mut self) {
        self.all.with(|all| all.remove(&self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_has_one_run_at_a_time() {
        let all = RunningPlans::default();
        let id = PlanId::try_from("plan-abcdefgh".to_owned()).unwrap();
        let run = all.begin(&id).unwrap();
        let refused = all.begin(&id).err().unwrap();
        assert_eq!(refused.code, Code::Busy);
        assert_eq!(refused.detail.unwrap()["reason"], "plan_running");
        assert!(all.holds(&id));
        drop(run);
        assert!(!all.holds(&id));
        assert!(all.begin(&id).is_ok());
    }
}
