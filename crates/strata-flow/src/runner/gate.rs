//! `gate: "deps"` steps (§4.11): wait while a dependency proposal in the
//! gate's scope is `Pending`. The proposals come from the caller
//! ([`Host::proposals`](super::Host::proposals)); this crate does not reach
//! the daemon or the store.

use std::collections::{BTreeMap, BTreeSet};

use strata_handoff::StepStatus;

use super::{Attempted, Proposal, ProposalState, Runner, StepFailure, record_mut};
use crate::envelope::StepError;
use crate::run::{ActionRequired, Phase, Wait, timestamp};
use crate::{GateScope, Reason, Result, RunState, Step};

/// A replacement chain longer than this is not followed further.
const MAX_HOPS: usize = 64;

impl Runner<'_, '_> {
    pub(super) fn deps_gate(&mut self, index: u8, step: &Step, attempt: u32) -> Result<Attempted> {
        let started = timestamp(self.engine.clock.now());
        let name = step.name.clone();
        self.update(|file| {
            file.cursor.attempt = attempt;
            file.cursor.pgid = None;
            let record = record_mut(file, index, &name);
            record.status = StepStatus::Pending;
            record.attempts = attempt;
            record.started.get_or_insert(started);
            record.reason = None;
            record.error = None;
            record.ended = None;
        })?;
        let resumed_here = self.gate_rerun.take() == Some(Reason::DepsPending);
        self.resumed = None;
        // The proposals this gate stopped for, if the run is back at it.
        let tracked: Vec<u64> = self
            .file()
            .wait
            .as_ref()
            .filter(|w| w.reason == Reason::DepsPending)
            .map(|w| w.proposals.clone())
            .unwrap_or_default();
        let pending = match self.pending(step, &tracked) {
            Ok(pending) => pending,
            Err(e) => {
                let failure = StepFailure {
                    reason: "deps_unavailable",
                    error: Some(StepError::of_error(&e)),
                };
                self.record_failure(index, attempt, &failure, None)?;
                return Ok(Attempted::Failed(failure));
            }
        };
        if pending.is_empty() {
            let reason = self.after_human.then_some("deps_approved");
            self.finish(index, StepStatus::Ok, reason)?;
            return Ok(Attempted::Settled);
        }
        let commands: Vec<String> = pending
            .iter()
            .map(|p| format!("git-strata deps approve {}", p.id))
            .collect();
        let first = &pending[0];
        let mut summary = format!(
            "{}: dependency proposal {} is pending approval",
            first.repo, first.id
        );
        if pending.len() > 1 {
            summary.push_str(&format!(
                " ({} pending in all); then: {}",
                pending.len(),
                commands[1..].join("; ")
            ));
        }
        let ids: Vec<u64> = pending.iter().map(|p| p.id).collect();
        // The same proposals again after a resume: no second event.
        let quiet = resumed_here && ids.iter().all(|id| tracked.contains(id));
        let action = ActionRequired {
            gate: Some("deps_approve".into()),
            command: commands.first().cloned(),
            resume: Some(self.resume_command()),
            see: None,
        };
        let info = self.stop_info(Some(index), summary, action);
        let wait = Wait {
            reason: Reason::DepsPending,
            gate: Some("deps_approve".into()),
            commands,
            proposals: ids,
            since: timestamp(self.engine.clock.now()),
        };
        self.stop(
            RunState::WaitingHuman,
            Some(Reason::DepsPending),
            quiet,
            info,
            Some(wait),
            |file| {
                file.cursor.phase = Phase::Gate;
                file.cursor.pgid = None;
                let record = record_mut(file, index, &step.name);
                record.status = StepStatus::Blocked;
                record.reason = Some(Reason::DepsPending.as_str().into());
            },
        )?;
        Ok(Attempted::Settled)
    }

    /// The `Pending` proposals the gate waits for, by ID: those in its scope
    /// on its repos, and those it stopped for before, each followed through
    /// `Superseded` to the proposal that replaced it.
    fn pending(&mut self, step: &Step, tracked: &[u64]) -> Result<Vec<Proposal>> {
        let repos = step
            .repos
            .clone()
            .unwrap_or_else(|| self.flow.named_repos());
        let session = self.file().session.clone();
        let listed = self.engine.host.proposals(&repos)?;
        let known: BTreeMap<u64, Proposal> = listed.iter().map(|p| (p.id, p.clone())).collect();
        let mut start: BTreeSet<u64> = listed
            .iter()
            .filter(|p| repos.contains(&p.repo))
            .filter(|p| match step.scope.unwrap_or_default() {
                GateScope::Repo => true,
                GateScope::Session => session.is_some() && p.session == session,
            })
            .map(|p| p.id)
            .collect();
        start.extend(tracked.iter().copied());
        let mut pending = BTreeMap::new();
        for id in start {
            let mut next = self.lookup(&known, id)?;
            let mut hops = 0;
            while let Some(proposal) = next {
                match proposal.state {
                    ProposalState::Superseded { by } if hops < MAX_HOPS => {
                        hops += 1;
                        next = self.lookup(&known, by)?;
                    }
                    // A chain too long to follow is not proof of approval.
                    ProposalState::Superseded { .. } | ProposalState::Pending => {
                        pending.insert(proposal.id, proposal);
                        break;
                    }
                    ProposalState::AwaitingPublish | ProposalState::Applied => break,
                }
            }
        }
        Ok(pending.into_values().collect())
    }

    fn lookup(&mut self, known: &BTreeMap<u64, Proposal>, id: u64) -> Result<Option<Proposal>> {
        match known.get(&id) {
            Some(p) => Ok(Some(p.clone())),
            None => self.engine.host.proposal(id),
        }
    }
}
