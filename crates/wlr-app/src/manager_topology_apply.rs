//! Carries a topology diff out on the running state (decision
//! `shared/auto-topology`): one dispatcher, one handler per transition.
//!
//! K1 fixes the contract: [`Server::apply_topology`] dispatches every
//! [`TopologyAction`]; merging (transition 1) lives in
//! `manager_topology_merge.rs` and is K2a, detaching (transition 2) lives in
//! `manager_topology_detach.rs` and is K2b (releasing a member that goes
//! nowhere, review K1-2, too), so the two are built apart.
use anyhow::Result;

use super::topology::{PlannedProcess, TopologyAction};
use super::{ExecutionFailures, OutputFailures, Server};

#[path = "manager_topology_detach.rs"]
mod detach;
#[path = "manager_topology_merge.rs"]
pub(crate) mod merge;

impl Server {
    /// Carries `actions` out in order; every action runs even after one
    /// failed, and the first error is returned. `Keep` changes nothing here
    /// (`reconcile` moves a kept process to its next assignment); `Launch`
    /// owes the separate process its ordinary launch; `Release` takes a
    /// member that goes nowhere off its process (K2b); `Retire` takes the
    /// outputs that no longer have an assignment or are disabled off the
    /// process (the stop paths own the rest: an absent output's process
    /// waits for its monitor).
    pub(crate) fn apply_topology(&mut self, actions: Vec<TopologyAction>) -> Result<()> {
        let mut result = Ok(());
        self.apply_topology_steps(actions, &mut ExecutionFailures::Command(&mut result));
        result
    }

    /// Carries out all actions and returns the first failure for each output.
    pub(super) fn apply_topology_with_failures(
        &mut self,
        actions: Vec<TopologyAction>,
    ) -> OutputFailures {
        let mut failures = OutputFailures::default();
        self.apply_topology_steps(actions, &mut ExecutionFailures::Outputs(&mut failures));
        failures
    }

    fn apply_topology_steps(
        &mut self,
        actions: Vec<TopologyAction>,
        failures: &mut ExecutionFailures<'_>,
    ) {
        for action in actions {
            match action {
                TopologyAction::Merge { into, outputs }
                | TopologyAction::Launch(PlannedProcess::Shared { id: into, outputs }) => {
                    failures.record(&outputs, self.apply_merge(&into, &outputs));
                }
                TopologyAction::Detach { process, output } => {
                    failures.record([&output], self.apply_detach(&process, &output));
                }
                TopologyAction::Launch(PlannedProcess::Separate { output, .. }) => {
                    self.queue_output_launch(&output);
                }
                TopologyAction::Release { process, output } => {
                    failures.record(
                        [&output],
                        self.release_group_member(&process, &output).map(drop),
                    );
                }
                TopologyAction::Retire(PlannedProcess::Shared { id, outputs }) => {
                    failures.step(|step| self.retire_planned(&id, &outputs, step));
                }
                // A separate process whose output has no assignment or is
                // disabled was stopped by its command; an absent one waits.
                TopologyAction::Keep(_)
                | TopologyAction::Retire(PlannedProcess::Separate { .. }) => {}
            }
        }
    }

    /// The members of Shared process `id` on `outputs` that have no
    /// assignment or are disabled leave it; the root retires after its last
    /// member. A member on an absent output keeps waiting for its monitor.
    fn retire_planned(
        &mut self,
        id: &str,
        outputs: &[String],
        failures: &mut ExecutionFailures<'_>,
    ) {
        for output in outputs {
            if self.enabled.contains(output) && self.desired.contains_key(output) {
                continue;
            }
            failures.record([output], self.release_group_member(id, output).map(drop));
        }
    }
}
