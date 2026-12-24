//! Output ownership derived from runtime state (decision `shared/output-owners`).

use super::{
    CandidatePhase, GroupMember, GroupWorker, MemberAddress, MemberStage, Stage, Worker,
    live_independent_worker, member_detached,
};
use crate::config::Assignment;
use crate::manager::{Pending, Ticket};
use crate::manager_runtime::Server;
#[cfg(all(test, target_os = "linux"))]
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager_runtime) enum IndependentSlot {
    Active,
    Candidate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager_runtime) enum GroupSlot {
    Running,
    Candidate,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::manager_runtime) enum Owner<'a> {
    Independent {
        slot: IndependentSlot,
        ticket: Ticket,
    },
    Member {
        id: &'a str,
        slot: GroupSlot,
        index: usize,
        /// The address contains both the generation and the member ticket.
        address: &'a MemberAddress,
    },
}

#[derive(Debug)]
pub(in crate::manager_runtime) struct OutputOwners<'a> {
    pub(in crate::manager_runtime) showing: Option<Owner<'a>>,
    pub(in crate::manager_runtime) preparing: Option<Owner<'a>>,
    /// An ambiguous role is empty and must not be treated as a free slot.
    pub(in crate::manager_runtime) conflicting: bool,
}

impl OutputOwners<'_> {
    fn owns_member(&self, address: &MemberAddress) -> bool {
        [self.showing, self.preparing].into_iter().any(|owner| {
            matches!(owner, Some(Owner::Member { address: current, .. }) if current == address)
        })
    }

    pub(in crate::manager_runtime) fn has_process(&self) -> bool {
        self.conflicting
            || self.showing.is_some()
            || matches!(
                self.preparing,
                Some(Owner::Independent { .. } | Owner::Member { .. })
            )
    }
}

#[derive(Debug, Clone, Copy)]
enum Role {
    Showing,
    Preparing,
}

impl Server {
    pub(in crate::manager_runtime) fn owners(&self, output: &str) -> OutputOwners<'_> {
        self.output_owners(output, None)
    }

    /// The poll temporarily takes its generation out of the runtime maps.
    pub(super) fn owns_member_signal(&self, group: &GroupWorker, address: &MemberAddress) -> bool {
        self.output_owners(&address.output, Some(group))
            .owns_member(address)
    }

    /// Whether the failure of this member is one of its group. A root names
    /// the reason and exits at once: a pass that reads both at the same time
    /// no longer finds a live owner, yet the reason is that of the change the
    /// root carried (decision `shared/no-candidate-without-output`).
    pub(super) fn owns_member_failure(&self, group: &GroupWorker, address: &MemberAddress) -> bool {
        self.owns_member_signal(group, address)
            || (!group.stopping
                && !group.crashed
                && !live_independent_worker(&group.worker)
                && self.generation_outputs(group).contains(&address.output))
    }

    /// A configure replaces the showing member's frame with preparation.
    /// When another process already prepares the output (a new generation
    /// or an independent candidate, e.g. after Shared is switched off), that
    /// process keeps the only preparing role (decision `shared/output-owners`).
    pub(super) fn owns_member_visual(&self, group: &GroupWorker, address: &MemberAddress) -> bool {
        let owners = self.output_owners(&address.output, Some(group));
        match owners.preparing {
            Some(Owner::Member {
                address: current, ..
            }) => current == address,
            Some(Owner::Independent { .. }) => false,
            _ => owners.owns_member(address),
        }
    }

    /// The member of a candidate on an output where nothing else shows: its
    /// frame may be the only picture there.
    pub(super) fn holds_the_only_picture(&self, member: &GroupMember) -> bool {
        let address = &member.expected.address;
        member.may_have_a_frame()
            && match self.owners(&address.output).showing {
                None => true,
                Some(Owner::Member { address: shown, .. }) => shown == address,
                Some(Owner::Independent { .. }) => false,
            }
    }

    /// The member at `address` is the one that shows its output.
    pub(in crate::manager_runtime) fn member_has_the_picture(
        &self,
        address: &MemberAddress,
    ) -> bool {
        match self.owners(&address.output).showing {
            Some(Owner::Member { address: shown, .. }) => shown == address,
            Some(Owner::Independent { .. }) => false,
            None => self
                .group_candidates
                .values()
                .flat_map(|group| &group.members)
                .any(|member| {
                    member.expected.address == *address && self.holds_the_only_picture(member)
                }),
        }
    }

    /// The same for a separate process that prepares on `name`.
    pub(in crate::manager_runtime) fn candidate_holds_the_only_picture(&self, name: &str) -> bool {
        self.candidates
            .get(name)
            .is_some_and(Worker::may_have_a_frame)
            && match self.owners(name).showing {
                None => true,
                Some(Owner::Independent { slot, .. }) => slot == IndependentSlot::Candidate,
                Some(Owner::Member { .. }) => false,
            }
    }

    fn output_owners<'a>(
        &'a self,
        output: &str,
        polled: Option<&'a GroupWorker>,
    ) -> OutputOwners<'a> {
        let mut showing = Ok(None);
        let mut preparing = Ok(None);
        self.visit_owners(output, polled, |role, owner| {
            let slot = match role {
                Role::Showing => &mut showing,
                Role::Preparing => &mut preparing,
            };
            if let Ok(slot_owner) = slot
                && let Some(previous) = slot_owner.replace(owner)
            {
                eprintln!(
                    "manager output {output}: competing {role:?} owners {previous:?} and {owner:?}"
                );
                *slot = Err(());
            }
        });
        let conflicting = showing.is_err() || preparing.is_err();
        debug_assert!(!conflicting, "output {output} has competing owners");
        OutputOwners {
            showing: showing.ok().flatten(),
            preparing: preparing.ok().flatten(),
            conflicting,
        }
    }

    /// The assignment of this exact independent worker ticket, in either State slot.
    pub(in crate::manager_runtime) fn candidate_assignment(
        &self,
        output: &str,
        ticket: Ticket,
    ) -> Option<&Assignment> {
        self.candidate_pending(output, ticket)
            .map(|pending| &pending.assignment)
    }

    fn candidate_pending(&self, output: &str, ticket: Ticket) -> Option<&Pending> {
        let state = self.state.outputs.get(output)?;
        [state.pending.as_ref(), state.candidate.as_ref()]
            .into_iter()
            .flatten()
            .find(|pending| pending.ticket == ticket)
    }

    pub(in crate::manager_runtime) fn independent_candidate_wanted(
        &self,
        output: &str,
        worker: &Worker,
    ) -> bool {
        // An independent apply changes the launched assignment. In-place
        // property commits require the output to have finished preparing.
        self.enabled.contains(output)
            && self
                .candidate_assignment(output, worker.ticket)
                .is_some_and(|assignment| {
                    self.desired.get(output) == Some(assignment)
                        && self.output_worker_matches(worker, assignment)
                })
    }

    pub(in crate::manager_runtime) fn independent_candidate_shows(
        &self,
        output: &str,
        worker: &Worker,
    ) -> bool {
        // After withdrawal the candidate owns the handoff even before its
        // first frame. The old process still holds resources until retirement.
        matches!(worker.stage, Stage::RetiringOld | Stage::Confirming)
            || (worker.stage == Stage::AudioHandoff
                && (self
                    .candidate_pending(output, worker.ticket)
                    .is_some_and(Pending::presented)
                    || self.completing_audio_visual_handoff(output, worker.ticket)))
    }

    fn member_wants_assignment(
        &self,
        group: &GroupWorker,
        member: &GroupMember,
        desired: &Assignment,
    ) -> bool {
        // Live edits reach the running generation for members the plan keeps
        // in it, and a candidate once it has taken over. A divergent property
        // can instead put the output in a new process.
        (group.effective_assignment(member) == desired
            || (member.fits_assignment(desired)
                && self.desired_group_of(&desired.output).as_deref() == Some(group.process_id())))
            && self.generation_serves(&group.worker, desired)
    }

    fn visit_owners<'a>(
        &'a self,
        output: &str,
        polled: Option<&'a GroupWorker>,
        mut visit: impl FnMut(Role, Owner<'a>),
    ) {
        let shown = std::cell::Cell::new(false);
        let mut visit = |role, owner| {
            shown.set(shown.get() || matches!(role, Role::Showing));
            visit(role, owner);
        };
        // What was told to show and has not taken over yet, and whether its
        // wallpaper is wanted.
        let mut presented = Vec::new();
        let assignment = self.desired.get(output);
        let desired = assignment.filter(|_| self.enabled.contains(output));
        let mut taking_over = false;
        let mut candidate_prepares = false;
        if let Some(worker) = self.candidates.get(output).filter(|worker| {
            live_independent_worker(worker) && !self.recovery.closed(worker.ticket)
        }) {
            let owner = Owner::Independent {
                slot: IndependentSlot::Candidate,
                ticket: worker.ticket,
            };
            let pending = self.candidate_pending(output, worker.ticket);
            let shows = self.independent_candidate_shows(output, worker);
            // An irreversible audio cut can finish on its ticket while a
            // newer sound waits for the output.
            let wanted = pending.is_some_and(|pending| {
                let target = if worker.stage == Stage::AudioHandoff {
                    self.desired.get(output)
                } else {
                    desired
                };
                target == Some(&pending.assignment)
                    && self.worker_pointer_matches(worker, &pending.assignment)
            });
            let sound_matches = || {
                pending
                    .is_some_and(|pending| self.worker_sound_matches(worker, &pending.assignment))
            };
            if shows {
                taking_over = true;
                visit(Role::Showing, owner);
            } else {
                let wanted = wanted && (worker.stage == Stage::AudioHandoff || sound_matches());
                candidate_prepares = wanted;
                if wanted {
                    visit(Role::Preparing, owner);
                } else if worker.may_have_a_frame() {
                    presented.push((owner, false));
                }
            }
        }
        for (slot, groups) in [
            (GroupSlot::Candidate, &self.group_candidates),
            (GroupSlot::Running, &self.groups),
        ] {
            let polled = polled.filter(|group| match slot {
                GroupSlot::Candidate => group.candidate_phase.is_some(),
                GroupSlot::Running => group.candidate_phase.is_none(),
            });
            for group in groups.values().chain(polled) {
                let id = group.process_id();
                if group.stopping
                    || group.crashed
                    || !live_independent_worker(&group.worker)
                    || self.recovery.closed(group.worker.ticket)
                {
                    continue;
                }
                let can_show = slot == GroupSlot::Running
                    || matches!(
                        group.candidate_phase,
                        Some(CandidatePhase::RetiringOld | CandidatePhase::Confirming)
                    );
                for (index, member) in group.members.iter().enumerate() {
                    let address = &member.expected.address;
                    if address.output != output
                        || member.stop_requested
                        || member_detached(member)
                        || matches!(member.stage, MemberStage::Detaching | MemberStage::Failed)
                    {
                        continue;
                    }
                    // Shared stop revokes the member itself with stop_requested.
                    let wanted = || {
                        assignment.is_some_and(|desired| {
                            self.member_wants_assignment(group, member, desired)
                                && !self.pointer_needs_separate(desired)
                        })
                    };
                    let has_frame =
                        matches!(member.stage, MemberStage::Confirming | MemberStage::Active);
                    if !can_show && member.may_have_a_frame() {
                        presented.push((
                            Owner::Member {
                                id,
                                slot,
                                index,
                                address,
                            },
                            wanted(),
                        ));
                        candidate_prepares = true;
                        continue;
                    }
                    let role = if can_show && has_frame {
                        // A first frame transfers the showing role before
                        // Stop reaches the previous process (decision `shared/output-owners`).
                        if slot == GroupSlot::Running && taking_over {
                            continue;
                        }
                        if slot == GroupSlot::Candidate {
                            taking_over = true;
                        }
                        Role::Showing
                    } else if slot == GroupSlot::Running
                        && member.stage == MemberStage::Waiting
                        && candidate_prepares
                    {
                        // Its monitor went away while a candidate prepares it, in
                        // a shared process or in one of its own. The member can
                        // bind again if that is refused; until then its ticket
                        // has no authority.
                        continue;
                    } else if wanted() {
                        Role::Preparing
                    } else {
                        continue;
                    };
                    if slot == GroupSlot::Candidate {
                        candidate_prepares = true;
                    }
                    visit(
                        role,
                        Owner::Member {
                            id,
                            slot,
                            index,
                            address,
                        },
                    );
                }
            }
        }
        if !taking_over
            && let Some(worker) = self.active.get(output).filter(|worker| {
                !worker.visual.withdrawn
                    && live_independent_worker(worker)
                    && !self.recovery.closed(worker.ticket)
            })
        {
            visit(
                Role::Showing,
                Owner::Independent {
                    slot: IndependentSlot::Active,
                    ticket: worker.ticket,
                },
            );
        }
        for (owner, wanted) in presented {
            // Where nothing else shows, its frame is the picture of the output,
            // whether the word of it has come or not.
            if !shown.get() {
                visit(Role::Showing, owner);
            } else if wanted {
                visit(Role::Preparing, owner);
            }
        }
    }

    /// The member whose effective assignment matches after its handoff has committed.
    pub(super) fn showing_member(&self, assignment: &Assignment) -> Option<&GroupMember> {
        let Owner::Member {
            id,
            slot: GroupSlot::Running,
            index,
            address,
        } = self.owners(&assignment.output).showing?
        else {
            return None;
        };
        let group = self.groups.get(id)?;
        let member = group.members.get(index)?;
        (member.stage == MemberStage::Active
            && &member.expected.address == address
            && group.effective_assignment(member) == assignment
            && self.generation_serves(&group.worker, assignment))
        .then_some(member)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::manager_runtime) fn output_owners_invariant(&self) -> Result<(), String> {
        let outputs: BTreeSet<&str> = self
            .state
            .outputs
            .keys()
            .chain(self.desired.keys())
            .chain(self.enabled.iter())
            .chain(self.active.keys())
            .chain(self.candidates.keys())
            .map(String::as_str)
            .chain(self.quarantine.iter().map(|worker| worker.output.as_str()))
            .chain(
                self.groups
                    .values()
                    .chain(self.group_candidates.values())
                    .flat_map(|group| {
                        group
                            .members
                            .iter()
                            .map(|member| member.expected.address.output.as_str())
                    }),
            )
            .collect();
        for output in outputs {
            let mut showing = Vec::new();
            let mut preparing = Vec::new();
            self.visit_owners(output, None, |role, owner| match role {
                Role::Showing => showing.push(owner),
                Role::Preparing => preparing.push(owner),
            });
            if showing.len() > 1 || preparing.len() > 1 {
                return Err(format!(
                    "{output} has competing owners: showing {showing:?}, preparing {preparing:?}"
                ));
            }
        }
        Ok(())
    }
}
