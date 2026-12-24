//! Why a process may leave the outputs it shows on. Only this module gives out
//! [`Leave`], and nothing ends a process or takes a member off without one: a
//! picture goes when another one is there, when the user ends it, when its
//! monitor is away, or for one of the named [`Claim`]s (decision
//! `manager/a-picture-goes-for-a-reason`). A command, the end of another process
//! or a compositor that came back is no reason.
use super::group_runtime::GroupWorker;
use super::group_runtime::output_owners::Owner;
use super::{Server, Stage, Worker, WorkerStop};
use crate::manager::group_control::MemberAddress;

/// What the caller knows and the state of the output does not tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    /// Another process shows there.
    Successor(Shown),
    /// Two processes do not fit into memory (decision
    /// `shared/group-candidate-fit`).
    NoRoom,
    /// The one retry of a shared process that ran out of a resource (decision
    /// `shared/group-make-before-break`).
    RetryForResources,
    /// A process that leaves holds the output, or no display answers: nothing
    /// can prepare beside the picture (decision `shared/detach-make-before-break`).
    OutputHeld,
}

/// The proof that a successor has its first frame up, or has begun a handoff
/// that cannot be undone (the sound of the output moved to it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown(());

impl Shown {
    pub(super) fn by(worker: &Worker) -> Option<Self> {
        (worker.stage.irreversible_handoff() || worker.stage == Stage::Active).then_some(Self(()))
    }

    pub(super) fn by_group(candidate: &GroupWorker) -> Option<Self> {
        candidate.candidate_took_over().then_some(Self(()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    NoPicture,
    StoppedByTheUser,
    MonitorAway,
    ServiceStops,
    Failed,
    LeavesAlready,
    Claimed(Claim),
}

/// The permission for a process to leave. It cannot be made elsewhere.
#[derive(Debug, Clone, Copy)]
#[must_use]
pub(super) struct Leave(Reason);

impl Leave {
    /// The process failed as `why` says: it serves its output no more.
    pub(super) fn failed(why: &str) -> Self {
        debug_assert!(!why.is_empty(), "a failure without a word");
        Self(Reason::Failed)
    }

    pub(super) fn to_successor(shown: Shown) -> Self {
        Self(Reason::Claimed(Claim::Successor(shown)))
    }

    /// `worker` was asked to go before, or its end was seen.
    pub(super) fn already(worker: &Worker) -> Option<Self> {
        (worker.stop != WorkerStop::NotRequested
            || !super::group_runtime::live_independent_worker(worker))
        .then_some(Self(Reason::LeavesAlready))
    }

    /// Every member of `group` has left, or was asked to.
    pub(super) fn after_its_members(group: &GroupWorker) -> Option<Self> {
        super::group_runtime::transitions::group_retiring(group)
            .then_some(Self(Reason::LeavesAlready))
    }

    /// The whole service stops.
    pub(super) fn with_the_service() -> Self {
        Self(Reason::ServiceStops)
    }

    #[cfg(test)]
    pub(super) fn test() -> Self {
        Self(Reason::NoPicture)
    }

    /// For the journal: why a process that shows leaves.
    fn journal(self, name: &str) {
        eprintln!("manager output {name}: its picture may go: {:?}", self.0);
    }
}

impl Server {
    /// Whether everything on `name` may leave, picture or not.
    pub(super) fn output_may_go_dark(&self, name: &str, claim: Option<Claim>) -> Option<Leave> {
        let reason = if self.recovery.shutdown_started() {
            Reason::ServiceStops
        } else if !self.enabled.contains(name) || !self.desired.contains_key(name) {
            Reason::StoppedByTheUser
        } else if self.output_absent(name) {
            Reason::MonitorAway
        } else {
            Reason::Claimed(claim?)
        };
        let leave = Leave(reason);
        leave.journal(name);
        Some(leave)
    }

    /// Whether the member at `address` may leave its output.
    pub(super) fn member_may_leave(
        &self,
        address: &MemberAddress,
        claim: Option<Claim>,
    ) -> Option<Leave> {
        let name = &address.output;
        if self.member_has_the_picture(address) {
            self.output_may_go_dark(name, claim)
        } else {
            Some(Leave(Reason::NoPicture))
        }
    }

    /// Whether the separate processes of `name` may leave.
    pub(super) fn separate_may_leave(&self, name: &str, claim: Option<Claim>) -> Option<Leave> {
        let shows = matches!(self.owners(name).showing, Some(Owner::Independent { .. }))
            || self.candidate_holds_the_only_picture(name);
        if shows {
            self.output_may_go_dark(name, claim)
        } else {
            Some(Leave(Reason::NoPicture))
        }
    }
    /// Whether `worker`, a candidate of `name` that lost its part there, may
    /// leave. It is out of the maps, so what shows is another process.
    pub(super) fn superseded_may_leave(&self, name: &str, worker: &Worker) -> Option<Leave> {
        let has_frame = worker.may_have_a_frame() || Shown::by(worker).is_some();
        if !has_frame || self.owners(name).showing.is_some() {
            Some(Leave(Reason::NoPicture))
        } else {
            self.output_may_go_dark(name, None)
        }
    }

    /// Every process of `name` belongs to a generation that is closed.
    pub(super) fn closed_may_leave(&self, name: &str) -> Option<Leave> {
        self.recovery
            .can_defer(name)
            .then_some(Leave(Reason::LeavesAlready))
    }

    /// Whether the candidate process of a group may leave with all its members.
    pub(super) fn group_candidate_may_leave(
        &self,
        candidate: &GroupWorker,
        claim: Option<Claim>,
    ) -> Option<Leave> {
        let mut leave = Leave(Reason::NoPicture);
        for address in candidate.live_addresses() {
            let member = self.member_may_leave(address, claim)?;
            if member.0 != Reason::NoPicture {
                leave = member;
            }
        }
        Some(leave)
    }
}
