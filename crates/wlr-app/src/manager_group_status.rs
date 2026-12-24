//! Status of Shared groups and their member outputs (diagnostics and control protocol),
//! split out of the group runtime so the status and the generation lifecycle
//! change independently (decision `shared/group-make-before-break`). Read-only over the server state.
use super::*;

impl Server {
    pub(crate) fn group_output_stage(&self, name: &str) -> Option<&'static str> {
        self.group_member_on(name).map(|member| match member.stage {
            MemberStage::Waiting => "waiting-for-output",
            MemberStage::Preparing => "preparing",
            MemberStage::Prepared => "prepared",
            MemberStage::Submitted | MemberStage::Confirming => "activating",
            MemberStage::Active if member.expected.current.is_some() => {
                "active-submitted-not-scanout"
            }
            MemberStage::Active => "native-unbound",
            MemberStage::Detaching if member.detach_overdue() => "failed",
            MemberStage::Detaching => "retiring-visual",
            MemberStage::Detached
            | MemberStage::CancelledUnbound
            | MemberStage::ReleasedAfterFailure => "stopped",
            MemberStage::Failed => "failed",
        })
    }
    /// Typed stage of a running group member, for control protocol status. A
    /// member of a retired group whose restart gave up needs `recover`.
    pub(crate) fn group_output_wire_stage(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::Stage> {
        self.group_member_on(name)
            .map(|member| {
                if member.detach_overdue() {
                    wlr_control::protocol::Stage::Failed
                } else {
                    member_wire_stage(member.stage, member.expected.current.is_some())
                }
            })
            .or_else(|| {
                self.group_member_fault(name)
                    .map(|_| wlr_control::protocol::Stage::RecoveryRequired)
            })
    }
    /// The outputs of the running process of group `id`, if it runs.
    pub(crate) fn running_group_outputs(&self, id: &str) -> Option<Vec<String>> {
        self.groups.get(id).map(|group| {
            group
                .members
                .iter()
                .map(|member| member.expected.address.output.clone())
                .collect()
        })
    }
    /// Outputs the running process still owns, for the protocol status.
    pub(in crate::manager_runtime) fn status_group_outputs(&self, id: &str) -> Option<Vec<String>> {
        self.groups.get(id).map(|group| {
            group
                .members
                .iter()
                .filter(|member| !member_detached(member))
                .map(|member| &member.expected.address.output)
                .filter(|output| !self.forgetting.contains(*output))
                .cloned()
                .collect()
        })
    }
    /// Whether the running generation of group `id` has released `output`.
    pub(in crate::manager_runtime) fn running_group_member_detached(
        &self,
        id: &str,
        output: &str,
    ) -> bool {
        self.groups.get(id).is_some_and(|group| {
            group
                .members
                .iter()
                .any(|member| member.expected.address.output == output && member_detached(member))
        })
    }
    /// The make-before-break candidate of group `id`, preparing next to its
    /// running generation (decision `shared/group-make-before-break`).
    fn group_candidate(&self, id: &str) -> Option<&GroupWorker> {
        self.group_candidates
            .values()
            .find(|candidate| candidate.specification.id == id)
    }
    /// Status overlay: a candidate of group `id` prepares. Until commit the
    /// group shows its running generation's stages, marked `reconfiguring`,
    /// never an empty or recovering group.
    pub(crate) fn group_candidate_transition(
        &self,
        id: &str,
    ) -> Option<wlr_control::protocol::Transition> {
        self.group_candidate(id)
            .map(|_| wlr_control::protocol::Transition::Reconfiguring)
    }
    /// Status overlay: a group candidate prepares a member on `name`.
    pub(crate) fn output_candidate_transition(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::Transition> {
        self.group_candidates
            .values()
            .flat_map(|candidate| &candidate.members)
            .any(|member| member.expected.address.output == name)
            .then_some(wlr_control::protocol::Transition::Reconfiguring)
    }
    pub(crate) fn group_status(&self) -> Vec<Value> {
        self.groups
            .values()
            .map(|group| {
                let mut value = group.status(self.audio.get(&group.owner.output));
                value["audio"] = json!(self.group_audio_status(&group.specification.id));
                // The candidate's generation is an internal detail until
                // commit: unstable diagnostics only.
                value["candidate"] = self.group_candidate(&group.specification.id).map_or(
                    Value::Null,
                    |candidate| {
                        json!({
                            "generation": candidate.worker.ticket.request,
                            "phase": candidate.candidate_phase.map(candidate_phase_name),
                        })
                    },
                );
                value
            })
            .collect()
    }
}

/// Typed stage of a group member. A member whose native session is active
/// but bound to no output waits for its output; a detaching one retires.
pub(super) fn member_wire_stage(stage: MemberStage, bound: bool) -> wlr_control::protocol::Stage {
    use wlr_control::protocol::Stage as WireStage;
    match stage {
        MemberStage::Waiting => WireStage::WaitingForOutput,
        MemberStage::Preparing => WireStage::Preparing,
        MemberStage::Prepared => WireStage::Prepared,
        MemberStage::Submitted | MemberStage::Confirming => WireStage::Activating,
        MemberStage::Active if bound => WireStage::Active,
        MemberStage::Active => WireStage::WaitingForOutput,
        MemberStage::Detaching => WireStage::Retiring,
        MemberStage::Detached
        | MemberStage::CancelledUnbound
        | MemberStage::ReleasedAfterFailure => WireStage::Stopped,
        MemberStage::Failed => WireStage::Failed,
    }
}

/// Diagnostics name of a candidate phase.
fn candidate_phase_name(phase: CandidatePhase) -> &'static str {
    match phase {
        CandidatePhase::Preparing { .. } => "preparing",
        CandidatePhase::Prepared => "prepared",
        CandidatePhase::Activating => "activating",
        CandidatePhase::RetiringOld => "retiring-old",
        CandidatePhase::Confirming => "confirming",
    }
}
