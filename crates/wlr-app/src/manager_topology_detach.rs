//! Transition 2 of decision `shared/auto-topology`: one output leaves a
//! Shared process for a process of its own, the others keep running in it,
//! down to a runtime group of one (the same path as one-presenter's
//! independent output through a Shared host, decision
//! `shared/one-presenter-output-control`).
//!
//! Make-before-break: the output's own process starts next to its member and
//! prepares while the member keeps showing; at the new process's first frame
//! the member detaches (`Keep{detach}`: the ordinary member stop) and the
//! new process confirms once the member is gone (`advance`, `RetiringOld`
//! with `replaces_member`). The root and the other members are never
//! restarted. When the output's own process cannot start next to the member
//! (another owner of the output is still retiring, or there is no display to
//! show on), the member detaches first and the launch is owed
//! (break-before-make).
//!
//! A failure before the first frame leaves the member showing; the rollback
//! restores the previous intent and the plan puts the output back.
//!
//! `Release` (review K1-2: the output goes to no process at all — switched
//! off, its assignment removed, forgotten) is the member detach alone:
//! [`Server::release_group_member`]; Merge (K2a) takes an output off its
//! previous Shared process with it too.
use anyhow::{Result, ensure};

use super::super::Server;
use super::super::group_runtime::output_owners::Owner;
use super::super::leave::{Claim, Shown};
use super::super::rejection::{Subject, launch_failure_code};

impl Server {
    /// `output` leaves the Shared process of internal group `process` for a
    /// process of its own. The plan in effect (`shared_desired`) must already
    /// have it outside every group.
    pub(in crate::manager_runtime) fn apply_detach(
        &mut self,
        process: &str,
        output: &str,
    ) -> Result<()> {
        ensure!(
            self.desired_group_of(output).is_none(),
            "output {output:?} leaves Shared process {process:?} but the plan keeps it in one"
        );
        // A candidate generation still preparing the output with the group
        // is not what the plan wants any more.
        self.supersede_group_candidate(process)?;
        if self.output_requires_recovery(output) {
            // Nothing can replace its picture until `recover`: it stays.
            return Ok(());
        }
        let wanted = self.enabled.contains(output);
        let assignment = self.desired.get(output).cloned();
        // The process of the plan may never have run: the output leaves the one
        // that shows it, unless that one gives it the wanted wallpaper already.
        let live = self.live_member(output).map(|(id, _)| id).filter(|id| {
            id == process
                || !(matches!(self.owners(output).preparing, Some(Owner::Member { .. }))
                    || assignment
                        .as_ref()
                        .is_some_and(|wanted| self.group_member_shows(output, wanted)))
        });
        let member = live.is_some();
        let process = live.as_deref().unwrap_or(process);
        let (Some(assignment), true, true) = (assignment, wanted, member) else {
            // Nothing to show, or no running member to replace: the member
            // (if any) leaves, an owed launch waits for the output.
            self.release_group_member(process, output, None)?;
            return Ok(());
        };
        if self.launches_wait_for_display() || !self.output_free_beside_member(output) {
            // Break-before-make: the member detaches, the launch waits for a
            // display or for the output's other owner. It is owed first: the
            // Shared process may be gone with the display already, and then
            // its end frees the output instead of the detach.
            self.release_group_member(process, output, Some(Claim::OutputHeld))?;
            return Ok(());
        }
        if let Err(error) = self.start_output_candidate(&assignment) {
            // The member keeps showing; the owed change ends `failed`.
            self.fail_transaction(
                &Subject::Output(output.to_owned()),
                launch_failure_code(&error),
                &crate::manager_runtime::bounded(&error),
            );
            return Err(error);
        }
        Ok(())
    }

    /// Detaches the member on `output` of the running Shared process
    /// `process` (`Keep{detach}`, the ordinary member stop); the root and
    /// the other members keep running, and the root retires by itself once
    /// its last member has detached. Changes neither the desired state nor
    /// the plan: the caller puts the output outside the group first, or the
    /// generation would count as incomplete and be rebuilt. Only the running
    /// generation, never a candidate. `Ok(false)`: `output` is no live
    /// member of `process` (already detaching, or another process), or its
    /// picture may not go; nothing is sent. The detach is over once
    /// [`Server::output_held_by_group`] is `false`.
    pub(in crate::manager_runtime) fn release_group_member(
        &mut self,
        process: &str,
        output: &str,
        claim: Option<Claim>,
    ) -> Result<bool> {
        let Some((id, index)) = self.live_member(output).filter(|(id, _)| id == process) else {
            return Ok(false);
        };
        self.detach_member(&id, index, claim)
    }

    /// The independent candidate on `output` showed its first frame next to
    /// a Shared member: that member detaches now.
    pub(in crate::manager_runtime) fn release_output_member(
        &mut self,
        output: &str,
        shown: Shown,
    ) -> Result<()> {
        if let Some((id, _)) = self.live_member(output) {
            self.release_group_member(&id, output, Some(Claim::Successor(shown)))?;
        }
        Ok(())
    }
}
