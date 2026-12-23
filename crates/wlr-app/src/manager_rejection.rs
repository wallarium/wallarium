//! Rollback of an accepted assignment that did not reach its first frame
//! (decision `manager/rollback-before-first-frame`), kept per output
//! (decisions `shared/auto-topology` transition 5, `protocol/v2-without-groups`).
//!
//! Every output an accepted change touched keeps its own [`Fallback`]: the
//! last settled assignment and its enabled flag. If the process preparing
//! the new assignment fails before its first frame, the manager saves the
//! previous assignments of its outputs again under a new revision
//! ([`Server::reject_assignment`]), records the rejection of each for status
//! (`last_rejected`) and sends one `transaction` `failed` per output. The
//! topology follows the restored intent (an independent output keeps
//! showing its previous wallpaper, its candidate was made before the old one
//! broke; a Shared process whose previous generation already retired
//! relaunches the previous assignments through the ordinary owed launch).
//! Settling an owed change clears the output's fallback and sends `committed`.
//! Settlement on the first frame also clears its rejection.
//!
//! Only the activation path rejects: a refusal before `accept` (admission)
//! changes nothing and records nothing here.
//!
//! An accepted change that sets up presentation owes each touched output
//! a terminal `transaction` event (decision `protocol/transaction-terminal-event`):
//! `committed` once the intended process shows the assignment and displaced
//! resources have retired (`applied: first-frame` or `applied: live`,
//! [`Server::settle_transactions`]); otherwise `failed` with its code.
//! A newer accepted change ends the old debt with `failed` and code
//! `superseded` at its own revision (decision `protocol/superseded-change-failed`).
//! A change of topology
//! moves a debt to the output's next process without an intermediate
//! `failed`. A Shared process ([`Subject::Group`]) is only the
//! internal key of the runtime: each member settles its own output's debt.
use super::*;
use crate::manager::PresentationCleanupBlocker;
use crate::manager_runtime::group_edit::Desired;
use crate::manager_runtime::group_runtime::Launch;
use crate::manager_runtime::group_runtime::output_owners::{GroupSlot, IndependentSlot, Owner};
use crate::manager_runtime::owned_scope::{Episode, IntentSnapshot};
use wlr_control::protocol;

pub(super) fn launch_failure_code(error: &anyhow::Error) -> protocol::RejectedCode {
    if error.is::<crate::manager::OutputRecoveryRequired>() {
        protocol::RejectedCode::RecoveryRequired
    } else {
        protocol::RejectedCode::ActivationFailed
    }
}

/// The process an event of the runtime is about: an independent output, or
/// a Shared process by its internal group id (never a protocol address).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Subject {
    /// An independent output.
    Output(String),
    /// A Shared process (internal group) by id.
    Group(String),
}

/// What an accepted change of one output replaced, restored if it fails
/// before its first frame.
#[derive(Debug, Clone)]
struct Fallback {
    /// The last settled assignment, including one saved while stopped or blocked.
    previous: Option<Assignment>,
    /// Whether the output was enabled before the change.
    enabled: bool,
    recovery: Option<RecoveryFallback>,
    /// The assignment the change saved. A later change of the output
    /// supersedes the fallback: nothing is rolled back.
    expected: Assignment,
}

/// The earlier recovery requirement and diagnostics of a blocked assignment
/// (decision `manager/rollback-before-first-frame`).
#[derive(Debug, Clone)]
struct RecoveryFallback {
    required: Option<protocol::Problem>,
    group_cleanup_ticket: Option<crate::manager::Ticket>,
    stale_cleanup_ticket: Option<crate::manager::Ticket>,
    presentation_cleanup: Vec<PresentationCleanupBlocker>,
    last_failure: Option<protocol::Problem>,
    episode: Option<Episode>,
}

impl RecoveryFallback {
    /// Keep the replaced problems here until the Store write succeeds.
    fn swap_problems(&mut self, output: &mut crate::manager::Output) {
        std::mem::swap(&mut self.required, &mut output.recovery_required);
        std::mem::swap(
            &mut self.group_cleanup_ticket,
            &mut output.group_cleanup_ticket,
        );
        std::mem::swap(
            &mut self.stale_cleanup_ticket,
            &mut output.stale_cleanup_ticket,
        );
        std::mem::swap(
            &mut self.presentation_cleanup,
            &mut output.presentation_cleanup,
        );
        std::mem::swap(&mut self.last_failure, &mut output.last_failure);
    }
}

/// The prior value of a topology setting, restored if an affected process
/// fails before its first frame.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingsFallback {
    previous: bool,
    expected: bool,
    outputs: BTreeSet<String>,
}

impl SettingsFallback {
    fn arm(previous: bool, expected: bool, outputs: BTreeSet<String>) -> Option<Self> {
        (!outputs.is_empty()).then_some(Self {
            previous,
            expected,
            outputs,
        })
    }

    fn take_for(slot: &mut Option<Self>, outputs: &[String], current: bool) -> Option<Self> {
        if slot
            .as_ref()
            .is_some_and(|fallback| outputs.iter().any(|name| fallback.outputs.contains(name)))
        {
            slot.take().filter(|fallback| current == fallback.expected)
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
struct SettingsFallbacks {
    shared_processes: Option<SettingsFallback>,
    pointer: Option<SettingsFallback>,
}

impl SettingsFallbacks {
    fn settle_output(&mut self, name: &str) {
        for slot in [&mut self.shared_processes, &mut self.pointer] {
            if let Some(settings) = slot {
                settings.outputs.remove(name);
                if settings.outputs.is_empty() {
                    *slot = None;
                }
            }
        }
    }
}

/// A rolled-back assignment, shown as `last_rejected` until the next
/// successful assignment of the same output.
#[derive(Debug, Clone)]
pub(crate) struct Rejected {
    code: protocol::RejectedCode,
    project: String,
    preset: Option<std::path::PathBuf>,
    message: String,
    revision: u64,
    at: Instant,
}

/// Armed fallbacks, recorded rejections and owed terminal events, per output.
#[derive(Debug, Default)]
pub(crate) struct Rejections {
    fallbacks: BTreeMap<String, Fallback>,
    held_fallbacks: BTreeMap<String, Fallback>,
    settings: SettingsFallbacks,
    rejected: BTreeMap<String, Rejected>,
    /// Per output: the revision of the latest accepted change that still
    /// owes its terminal `transaction` event.
    owed: BTreeMap<String, OwedTransaction>,
    /// Per (accepted revision, output): the worker generations still retiring.
    removals: BTreeMap<(u64, String), BTreeSet<u64>>,
    property_restore: Option<PropertyRestore>,
}

#[derive(Debug, Clone, Copy)]
struct OwedTransaction {
    revision: u64,
    cleanup: Option<PresentationCleanup>,
}

#[derive(Debug, Clone, Copy)]
struct PresentationCleanup {
    deadline: Option<Instant>,
    /// The process that supplied this revision's first frame.
    first_frame: Option<PresentationProcess>,
}

impl OwedTransaction {
    fn wait_for_cleanup(&mut self, first_frame: Option<PresentationProcess>) {
        let cleanup = self.cleanup.get_or_insert(PresentationCleanup {
            deadline: None,
            first_frame: None,
        });
        cleanup.deadline.get_or_insert_with(|| {
            Instant::now() + WORKER_STOP_GRACE + WORKER_KILL_RETRY_DELAY + ESCALATION_REAP
        });
        if first_frame.is_some() {
            cleanup.first_frame = first_frame;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentationProcess {
    Independent(u64),
    Shared(u64),
}

impl Rejections {
    pub(super) fn rollback_assignments<'a>(
        &'a self,
        desired: &'a BTreeMap<String, Assignment>,
        enabled: &'a BTreeSet<String>,
    ) -> impl Iterator<Item = &'a Assignment> {
        self.fallbacks
            .iter()
            .chain(&self.held_fallbacks)
            .filter_map(move |(name, fallback)| {
                (enabled.contains(name) && desired.get(name) == Some(&fallback.expected))
                    .then_some(fallback.previous.as_ref())
                    .flatten()
            })
    }
}

/// Tracks which previews still need their own completion while apply runs.
#[derive(Debug)]
struct PropertyRestore {
    accepted: u64,
    outputs: BTreeSet<String>,
    debts: BTreeMap<String, OwedTransaction>,
}

/// Longest diagnostic kept in a rejection (the wire `message` bound is 2048).
const MESSAGE_BYTES: usize = 1024;

impl Rejections {
    /// Status form of the rejection of `output`, if any.
    pub(crate) fn wire(&self, output: &str) -> Option<protocol::RejectedAssignment> {
        self.rejected
            .get(output)
            .map(|rejected| protocol::RejectedAssignment {
                target: protocol::Target::Output(output.to_owned()),
                project: rejected.project.clone(),
                preset: rejected.preset.clone(),
                code: rejected.code,
                message: rejected.message.clone(),
                revision: rejected.revision,
                // Whole seconds: a millisecond clock would make every
                // published snapshot differ from the previous one.
                since_ms: rejected.at.elapsed().as_secs().saturating_mul(1000),
            })
    }

    /// Drops the fallback and rejection of a forgotten output. The caller
    /// ends its owed transaction before forgetting it.
    pub(crate) fn forget(&mut self, name: &str) {
        self.fallbacks.remove(name);
        self.rejected.remove(name);
        self.settings.settle_output(name);
    }

    /// Output `name` owes an accepted change its terminal event.
    pub(crate) fn owes(&self, name: &str) -> bool {
        self.owed.contains_key(name)
    }

    /// Armed fallback of `output` (tests).
    #[cfg(test)]
    pub(crate) fn armed(&self, output: &str) -> bool {
        self.fallbacks.contains_key(output)
    }

    /// Accepted revision `output` owes a terminal event for.
    pub(crate) fn owed(&self, output: &str) -> Option<u64> {
        self.owed.get(output).map(|debt| debt.revision)
    }

    pub(super) fn cleanup_deadline(&self) -> Option<Instant> {
        self.owed
            .values()
            .filter_map(|debt| debt.cleanup.and_then(|cleanup| cleanup.deadline))
            .min()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn test_set_cleanup_deadline(&mut self, name: &str, deadline: Instant) {
        self.owed
            .get_mut(name)
            .and_then(|debt| debt.cleanup.as_mut())
            .expect("presented output waiting for cleanup")
            .deadline = Some(deadline);
    }

    /// The armed `shared_processes` fallback, as (previous, outputs) (tests).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn settings_armed(&self) -> Option<(bool, BTreeSet<String>)> {
        self.settings
            .shared_processes
            .as_ref()
            .map(|settings| (settings.previous, settings.outputs.clone()))
    }
}

/// Enabled outputs affected by a change of desired topology. Assignment
/// additions belong to the apply.
pub(super) fn process_changes(
    previous: &Desired,
    next: &Desired,
    enabled: &BTreeSet<String>,
) -> BTreeSet<String> {
    next.assignments
        .keys()
        .filter(|name| enabled.contains(*name) && previous.assignments.contains_key(*name))
        .filter(
            |name| match (previous.group_of(name), next.group_of(name)) {
                (Some(before), Some(after)) => {
                    // A smaller plan can leave the retained members in place.
                    // Growth affects the whole planned group, even before it runs.
                    before.id != after.id
                        || after.members.iter().any(|member| {
                            enabled.contains(member) && !before.members.contains(member)
                        })
                }
                (None, None) => false,
                _ => true,
            },
        )
        .cloned()
        .collect()
}

fn bounded_message(reason: &str) -> String {
    crate::manager::bounded_text(reason, MESSAGE_BYTES)
}

impl Server {
    /// The same Store write saves the new intent and keeps the sound of its rollback targets.
    pub(super) fn save_with_rejections(
        &mut self,
        arm: impl FnOnce(&mut Self),
        save: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let before = self.rejections.fallbacks.clone();
        arm(self);
        let saved = save(self);
        if saved.is_err() && !self.uncertain {
            self.rejections.fallbacks = before;
        }
        saved
    }

    /// Arms rollback to the last settled intent (decision `manager/rollback-before-first-frame`).
    ///
    /// An output with no preparation or pending change keeps its saved
    /// assignment if stopped or waiting for explicit recovery before its first
    /// frame. Otherwise the shown or confirmed assignment is the fallback.
    pub(super) fn arm_rejections(
        &mut self,
        previous: &Desired,
        previous_enabled: &BTreeSet<String>,
        touched: &BTreeSet<String>,
    ) {
        self.arm_rejections_from(previous, previous_enabled, touched, None);
    }

    /// The independent command path changes its recovery intent before saving.
    /// Its snapshot supplies the episode from before that change.
    pub(super) fn arm_rejections_from(
        &mut self,
        previous: &Desired,
        previous_enabled: &BTreeSet<String>,
        touched: &BTreeSet<String>,
        recovery_before: Option<&IntentSnapshot>,
    ) {
        let next = self.desired_edit();
        for name in touched {
            let before = previous.assignments.get(name);
            let after = next.assignments.get(name);
            if before == after {
                continue;
            }
            let Some(after) = after else {
                // The assignment is gone: nothing to roll back to it.
                self.rejections.fallbacks.remove(name);
                continue;
            };
            // Owners already see the new desired assignment. The pending ticket
            // or transaction can still describe the change being superseded.
            let owners = self.owners(name);
            let was_enabled = previous_enabled.contains(name);
            let owes_change = self.rejections.owes(name);
            let output = self.state.outputs.get(name);
            let idle = !owes_change
                && !owners.conflicting
                && owners.preparing.is_none()
                && output
                    .is_none_or(|output| output.pending.is_none() && output.candidate.is_none());
            let recovery = output
                .filter(|output| {
                    idle && owners.showing.is_none()
                        && was_enabled
                        && before.is_some()
                        && output.confirmed.is_none()
                })
                .and_then(|output| {
                    if output.stale_cleanup_ticket.is_some()
                        || !output.presentation_cleanup.is_empty()
                    {
                        return None;
                    }
                    let required = output.recovery_required.as_ref()?;
                    let episode = match recovery_before {
                        Some(snapshot) => snapshot.episode(name),
                        None => self.recovery.episode(name),
                    };
                    if episode.is_some_and(Episode::retry_pending)
                        || previous.group_of(name).is_some_and(|group| {
                            self.recovery
                                .retry_pending(&format!("@shared:{}", group.id))
                        })
                    {
                        return None;
                    }
                    Some(RecoveryFallback {
                        required: Some(required.clone()),
                        // The restored assignment waits for explicit recover.
                        group_cleanup_ticket: None,
                        stale_cleanup_ticket: None,
                        presentation_cleanup: Vec::new(),
                        last_failure: output.last_failure.clone(),
                        episode: episode.filter(|episode| episode.awaits_recover()).cloned(),
                    })
                });
            let (rollback, enabled, recovery) =
                match (owners.showing, self.rejections.fallbacks.get(name)) {
                    (None, _) if idle && !was_enabled => (before, false, None),
                    (None, _) if recovery.is_some() => (before, true, recovery),
                    (None, Some(earlier))
                        if owes_change
                            && before == Some(&earlier.expected)
                            && (!earlier.enabled || earlier.recovery.is_some())
                            && earlier.previous.is_some() =>
                    {
                        // A pending replacement still rolls back to the settled
                        // stopped or blocked intent it replaced.
                        (
                            earlier.previous.as_ref(),
                            earlier.enabled,
                            earlier.recovery.clone(),
                        )
                    }
                    (showing, earlier) => {
                        let rollback = self.rollback_assignment(name, showing);
                        let enabled = earlier
                            .filter(|earlier| {
                                showing.is_none() && earlier.previous.as_ref() == rollback
                            })
                            .map_or(was_enabled, |earlier| earlier.enabled);
                        (rollback, enabled, None)
                    }
                };
            let fallback = Fallback {
                previous: rollback.cloned(),
                enabled: rollback.is_some() && enabled,
                recovery,
                expected: after.clone(),
            };
            self.rejections.fallbacks.insert(name.clone(), fallback);
        }
    }

    /// The showing owner's assignment can precede its durable confirmation
    /// during a handoff (decision `shared/output-owners`). After audio
    /// withdrawal the successor waits for this fallback to finish presenting.
    fn rollback_assignment(&self, name: &str, showing: Option<Owner<'_>>) -> Option<&Assignment> {
        let confirmed = self
            .state
            .outputs
            .get(name)
            .and_then(|output| output.confirmed.as_ref());
        match showing {
            Some(Owner::Independent {
                slot: IndependentSlot::Candidate,
                ticket,
            }) => self.candidate_assignment(name, ticket),
            Some(Owner::Member {
                id, slot, address, ..
            }) => {
                let group = match slot {
                    GroupSlot::Running => self.groups.get(id),
                    GroupSlot::Candidate => self.group_candidates.get(id),
                }?;
                self.candidate_assignment(name, address.ticket)
                    // The confirmed assignment of a running member includes live edits.
                    .or_else(|| confirmed.filter(|assignment| group.member_shows(assignment)))
                    .or_else(|| {
                        group
                            .shown_members()
                            .find_map(|(output, assignment)| (output == name).then_some(assignment))
                    })
            }
            Some(Owner::Launch) => None,
            Some(Owner::Independent {
                slot: IndependentSlot::Active,
                ..
            })
            | None => confirmed,
        }
    }

    pub(super) fn arm_shared_processes_rejection(
        &mut self,
        previous: bool,
        expected: bool,
        outputs: BTreeSet<String>,
    ) {
        self.rejections.settings.shared_processes =
            SettingsFallback::arm(previous, expected, outputs);
    }

    pub(super) fn arm_pointer_rejection(
        &mut self,
        previous: bool,
        expected: bool,
        outputs: BTreeSet<String>,
    ) {
        self.rejections.settings.pointer = SettingsFallback::arm(previous, expected, outputs);
    }

    /// The process of output `name` shows its current assignment, including
    /// changes it took live, and nothing replaces that process.
    fn output_shown(&self, name: &str) -> bool {
        match self.desired_group_of(name) {
            // A make-before-break candidate carries the current assignment
            // until it commits; the running generation next to it shows an
            // older one (decision `shared/group-make-before-break`).
            Some(id) => {
                !self.group_candidates.contains_key(&id)
                    && self.group_running(&format!("@shared:{id}"))
                    && self.desired.get(name).is_some_and(|assignment| {
                        self.groups.get(&id).is_some_and(|group| {
                            group.member_shows(assignment)
                                && self.generation_serves(&group.worker, assignment)
                        })
                    })
            }
            None => self.active.get(name).is_some_and(|worker| {
                self.desired.get(name).is_some_and(|assignment| {
                    self.state
                        .outputs
                        .get(name)
                        .and_then(|output| output.confirmed.as_ref())
                        == Some(assignment)
                        && self.output_worker_matches(worker, assignment)
                })
            }),
        }
    }

    /// The outputs of the process `subject`: the output itself, or the
    /// desired members of the Shared process (its running or candidate
    /// generation's when it is no longer desired).
    pub(super) fn subject_outputs(&self, subject: &Subject) -> Vec<String> {
        match subject {
            Subject::Output(name) => vec![name.clone()],
            Subject::Group(id) => self
                .desired_edit()
                .group(id)
                .map(|entry| entry.members.clone())
                .or_else(|| self.running_group_outputs(id))
                .or_else(|| {
                    self.group_candidates.get(id).map(|candidate| {
                        candidate
                            .shown_members()
                            .map(|(output, _)| output.to_owned())
                            .collect()
                    })
                })
                .unwrap_or_default(),
        }
    }

    /// The outputs whose current intent generation `group` carries: members
    /// that are still desired in its Shared process with the assignment it
    /// carries. A superseded generation cannot fail a newer change.
    pub(super) fn generation_outputs(
        &self,
        group: &crate::manager_runtime::group_runtime::GroupWorker,
    ) -> Vec<String> {
        let id = group.process_id();
        group
            .shown_members()
            .filter(|(name, assignment)| {
                self.desired_group_of(name).as_deref() == Some(id)
                    && self.desired.get(*name) == Some(*assignment)
                    && self.generation_serves(&group.worker, assignment)
            })
            .map(|(name, _)| name.to_owned())
            .collect()
    }

    /// Runs `retire` with the armed fallbacks and the owed terminal events
    /// of the outputs of `subject` set aside, then restores them. Retiring
    /// a candidate leaves what is shown as the rollback target (decision
    /// `shared/group-make-before-break`). The accepted command settles any
    /// superseded debts separately.
    pub(super) fn holding_fallback<T>(
        &mut self,
        subject: &Subject,
        retire: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let outputs = self.subject_outputs(subject);
        let held: Vec<_> = outputs
            .into_iter()
            .map(|name| {
                let fallback = self.rejections.fallbacks.remove(&name).map(|fallback| {
                    self.rejections
                        .held_fallbacks
                        .insert(name.clone(), fallback);
                });
                let owed = self.rejections.owed.remove(&name);
                (name, fallback.is_some(), owed)
            })
            .collect();
        let settings = std::mem::take(&mut self.rejections.settings);
        let result = retire(self);
        for (name, held_fallback, owed) in held {
            if held_fallback && let Some(fallback) = self.rejections.held_fallbacks.remove(&name) {
                self.rejections.fallbacks.insert(name.clone(), fallback);
            }
            if let Some(debt) = owed {
                self.rejections.owed.insert(name, debt);
            }
        }
        self.rejections.settings = settings;
        result
    }

    /// The accepted command wants the `touched` outputs shown: each owes
    /// one terminal `transaction` event for the current (accepted) revision,
    /// whatever process shows it. Without a display to show it on, the change
    /// ends at once; its assignment stays desired and its launch waits.
    pub(super) fn owe_transactions(&mut self, touched: &BTreeSet<String>) {
        self.record_transactions(touched);
        if !touched.is_empty()
            && let Err(error) = self.reach_display()
        {
            self.fail_waiting_transactions(&format!(
                "the desktop session ended and no other display answers: {error}"
            ));
        }
    }

    /// After saving the intent, ends any older debt before recording the new
    /// one.
    fn record_transactions(&mut self, touched: &BTreeSet<String>) {
        for name in touched {
            self.launch_budgets.remove(name);
            self.supersede_transaction(name);
            self.rejections.owed.insert(
                name.clone(),
                OwedTransaction {
                    revision: self.revision,
                    cleanup: None,
                },
            );
        }
    }

    /// Ends an older debt when a newer accepted revision takes effect.
    pub(super) fn supersede_transaction(&mut self, name: &str) {
        if let Some(revision) = self.rejections.owed(name)
            && revision < self.revision
        {
            self.rejections.owed.remove(name);
            self.emit_superseded(name, revision, self.revision);
        }
    }

    fn emit_superseded(&mut self, name: &str, revision: u64, superseding_revision: u64) {
        self.emit_one(
            name.to_owned(),
            protocol::TransactionPhase::Failed,
            revision,
            Some(format!(
                "superseded by a newer change (revision {superseding_revision})"
            )),
            Some(protocol::RejectedCode::Superseded),
            None,
        );
    }

    /// A stopped attempt leaves its desired assignment and last rejection intact.
    pub(super) fn interrupt_transactions(&mut self, reason: &str) {
        for (output, debt) in std::mem::take(&mut self.rejections.owed) {
            self.rejections.fallbacks.remove(&output);
            self.settle_settings_output(&output);
            self.events
                .shutdown_transactions
                .push(protocol::Event::Transaction {
                    output,
                    phase: protocol::TransactionPhase::Failed,
                    revision: debt.revision,
                    message: Some(reason.to_owned()),
                    code: Some(protocol::RejectedCode::Superseded),
                    applied: None,
                });
        }
    }

    /// A launch for output `name` is owed: its own, or its Shared process's.
    pub(super) fn launch_owed_for(&self, name: &str) -> bool {
        self.launches.contains(&Launch::Output(name.to_owned()))
            || self
                .desired_group_of(name)
                .is_some_and(|id| self.launches.contains(&Launch::Group(id)))
    }

    /// Checks whether the output needs explicit recovery.
    pub(super) fn output_requires_recovery(&self, name: &str) -> bool {
        self.state
            .outputs
            .get(name)
            .is_some_and(|output| output.recovery_required.is_some())
    }

    /// Ends the debt of a launch that needs explicit recovery to start,
    /// preserving the fallback of each affected output.
    pub(super) fn fail_recovery_blocked_launch(&mut self, launch: &Launch) {
        self.fail_recovery_blocked_launch_with_reason(
            launch,
            crate::manager::OutputRecoveryRequired::MESSAGE,
        );
    }

    pub(super) fn fail_recovery_blocked_launch_with_reason(
        &mut self,
        launch: &Launch,
        reason: &str,
    ) {
        self.launches.remove(launch);
        let outputs = match launch {
            Launch::Output(name) => vec![name.clone()],
            Launch::Group(id) => {
                let mut names = self.subject_outputs(&Subject::Group(id.clone()));
                names.retain(|name| self.enabled.contains(name));
                names
            }
        };
        self.fail_outputs(&outputs, protocol::RejectedCode::RecoveryRequired, reason);
    }

    pub(super) fn fail_blocked_wallpaper_outputs(&mut self, blocked: &BTreeSet<String>) {
        self.record_transactions(blocked);
        for name in blocked {
            self.fail_recovery_blocked_launch(&Launch::Output(name.clone()));
        }
    }

    /// Ends a blocked first-frame transaction and keeps its desired assignment for recover.
    pub(super) fn fail_recovery_blocked_commit(&mut self, name: &str, reason: &str) {
        self.rejections.fallbacks.remove(name);
        self.fail_output(name, protocol::RejectedCode::RecoveryRequired, reason);
    }

    /// Ends presentation debt when the exited active worker has no successor.
    pub(super) fn fail_transaction_after_active_exit(
        &mut self,
        name: &str,
        worker: &Worker,
        reason: &str,
    ) {
        // An unclean resource exhaustion keeps its recovery barrier after the
        // worker has exited and can no longer finish the accepted change.
        let unclean_exhaustion = worker.clean == Some(false) && worker.exhausted.is_some();
        if self.rejections.owes(name)
            && self.enabled.contains(name)
            && self.desired.contains_key(name)
            && (unclean_exhaustion || !self.output_requires_recovery(name))
            && !self.active.contains_key(name)
            && !self.candidates.contains_key(name)
            && !self.output_held_by_group(name)
            && !self.launch_owed_for(name)
            && !self.recovery.apply_queued(name)
            && !self.recovery.retry_pending(name)
        {
            self.fail_output(name, protocol::RejectedCode::ActivationFailed, reason);
        }
    }

    /// Settles owed outputs whose intended process shows the assignment and
    /// whose displaced resources are gone. A newer command that stops or
    /// removes an output ends its debt with `failed/superseded`.
    /// Cheap when nothing is owed; the publisher runs it after every loop
    /// iteration.
    pub(crate) fn settle_transactions(&mut self) {
        self.settle_transactions_at(Instant::now());
    }

    pub(super) fn settle_transactions_at(&mut self, now: Instant) {
        // The loop can publish the saved status and superseded revisions
        // before applying the accepted change to the running processes.
        if self.accepted_work.is_some() || self.rejections.owed.is_empty() {
            return;
        }
        // An output whose sound takes the change live settles below; one whose
        // live change failed waits for its rebuilt sound.
        self.sync_live_wallpaper_sound();
        let owed: Vec<String> = self.rejections.owed.keys().cloned().collect();
        for name in owed {
            let wanted = self.desired.contains_key(&name) && self.enabled.contains(&name);
            if !wanted {
                self.supersede_transaction(&name);
                continue;
            }
            if let Some(cleanup) = self
                .rejections
                .owed
                .get_mut(&name)
                .and_then(|debt| debt.cleanup.as_mut())
                && cleanup.deadline.is_some_and(|deadline| now >= deadline)
            {
                cleanup.deadline = None;
                let blockers = self.presentation_cleanup_blockers(&name);
                if !blockers.is_empty() {
                    const REASON: &str =
                        "displaced resources still held after the presentation cleanup deadline";
                    if let Some(output) = self.state.outputs.get_mut(&name)
                        && output.record_presentation_cleanup(blockers, REASON)
                    {
                        self.store_owed = true;
                        self.waker.wake();
                    }
                    self.fail_recovery_blocked_commit(&name, REASON);
                    continue;
                }
            }
            if self.superseded_candidate_holds_output(&name) {
                continue;
            }
            if !self.launch_owed_for(&name) && !self.output_requires_recovery(&name) {
                self.commit_shown_transaction(&name);
            }
        }
    }

    /// Bounds the debt while the presentation waits for displaced resources.
    pub(super) fn defer_transaction_cleanup(&mut self, name: &str) {
        if let Some(debt) = self.rejections.owed.get_mut(name) {
            debt.wait_for_cleanup(None);
        }
    }

    /// Settles a running owner's change after cleanup, preserving first-frame
    /// attribution only for the process and revision that supplied that frame.
    pub(super) fn commit_shown_transaction(&mut self, name: &str) -> bool {
        let Some(process) = self.showing_transaction_process(name) else {
            return false;
        };
        if self.displaced_resources_held(name, process) {
            self.defer_transaction_cleanup(name);
            return false;
        }
        let applied = if self
            .rejections
            .owed
            .get(name)
            .and_then(|debt| debt.cleanup)
            .is_some_and(|cleanup| cleanup.first_frame == Some(process))
        {
            protocol::Applied::FirstFrame
        } else {
            protocol::Applied::Live
        };
        self.commit_transaction(name, applied);
        true
    }

    fn commit_transaction(&mut self, name: &str, applied: protocol::Applied) {
        let Some((name, debt)) = self.rejections.owed.remove_entry(name) else {
            return;
        };
        let fallback = self.rejections.fallbacks.remove(&name);
        if applied == protocol::Applied::FirstFrame {
            self.rejections.rejected.remove(&name);
            if fallback.is_some() {
                // Cleanup delayed settlement past the frame's Store write.
                // The next write can prune sound kept only for this fallback.
                self.store_owed = true;
                self.waker.wake();
            }
        }
        self.settle_settings_output(&name);
        self.emit_one(
            name,
            protocol::TransactionPhase::Committed,
            debt.revision,
            None,
            None,
            Some(applied),
        );
    }

    /// Keeps older debts out of apply's settlement pass and returns the
    /// outputs whose transaction still belongs to preview restoration.
    pub(super) fn hold_property_transactions(
        &mut self,
        outputs: BTreeSet<String>,
        accepted: u64,
        apply: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<BTreeSet<String>> {
        let debts = outputs
            .iter()
            .filter_map(|output| self.rejections.owed.remove_entry(output))
            .collect();
        self.rejections.property_restore = Some(PropertyRestore {
            accepted,
            outputs,
            debts,
        });
        let result = apply(self);
        let PropertyRestore {
            outputs: mut restore,
            debts,
            ..
        } = self
            .rejections
            .property_restore
            .take()
            .expect("apply runs without nesting property commands");
        restore.retain(|output| self.rejections.owed(output) != Some(accepted));
        for (output, debt) in debts {
            if let Some(superseding_revision) = self.rejections.owed(&output)
                && superseding_revision > debt.revision
            {
                self.emit_superseded(&output, debt.revision, superseding_revision);
            } else {
                self.rejections.owed.insert(output, debt);
            }
        }
        result.map(|()| restore)
    }

    /// An unchanged output's apply completes when its live preview restoration does.
    pub(super) fn complete_property_restore(
        &mut self,
        output: String,
        revision: u64,
        result: std::result::Result<(), &str>,
    ) {
        if let Some(owed_revision) = self.rejections.owed(&output)
            && owed_revision <= revision
        {
            self.rejections.owed.remove(&output);
            if owed_revision == revision {
                self.settle_settings_output(&output);
            } else {
                self.emit_superseded(&output, owed_revision, revision);
            }
        }
        let (phase, message, code, applied) = match result {
            Ok(()) => (
                protocol::TransactionPhase::Committed,
                None,
                None,
                Some(protocol::Applied::Live),
            ),
            Err(reason) => (
                protocol::TransactionPhase::Failed,
                Some(bounded_message(reason)),
                Some(protocol::RejectedCode::ActivationFailed),
                None,
            ),
        };
        self.emit_one(output, phase, revision, message, code, applied);
    }

    /// Whether the showing process can satisfy the accepted assignment live.
    pub(super) fn output_shows_wanted_assignment(&self, name: &str) -> bool {
        (self.desired_group_of(name).is_none() || !self.launch_owed_for(name))
            && self.showing_transaction_process(name).is_some()
    }

    /// The independent worker of `ticket` shows the accepted assignment, and
    /// no other process prepares the output.
    pub(super) fn independent_shows_wanted_assignment(
        &self,
        name: &str,
        ticket: crate::manager::Ticket,
    ) -> bool {
        matches!(
            self.showing_transaction_process(name),
            Some(PresentationProcess::Independent(request)) if request == ticket.request
        )
    }

    fn showing_transaction_process(&self, name: &str) -> Option<PresentationProcess> {
        let output = self.state.outputs.get(name)?;
        let assignment = self.desired.get(name)?;
        let desired_group = self.desired_group_of(name);
        match self.owners(name).showing? {
            Owner::Member {
                id,
                slot: GroupSlot::Running,
                ..
            } => {
                let group = self.groups.get(id)?;
                let shows = if let Some(wanted) = desired_group {
                    wanted == id && self.output_shown(name)
                } else {
                    // A rollback can keep a compatible running member as
                    // this output's process (review K6-5).
                    output.candidate.is_none() && self.group_member_shows(name, assignment)
                };
                shows.then_some(PresentationProcess::Shared(group.worker.ticket.request))
            }
            Owner::Independent {
                slot: IndependentSlot::Active,
                ticket,
            } if desired_group.is_none()
                && output.candidate.is_none()
                && output.pending.is_none()
                && output.running
                && self
                    .active
                    .get(name)
                    .is_some_and(|worker| worker.stage == Stage::Active)
                && self.output_shown(name) =>
            {
                Some(PresentationProcess::Independent(ticket.request))
            }
            _ => None,
        }
    }

    fn displaced_resources_held(&self, name: &str, process: PresentationProcess) -> bool {
        match process {
            PresentationProcess::Shared(request) => {
                self.output_held_independently(name)
                    || self.output_held_by_other_group(name, Some(request))
            }
            PresentationProcess::Independent(request) => {
                self.output_held_by_group(name)
                    || self
                        .independent_resource_generations(name)
                        .any(|held| held != request)
            }
        }
    }

    fn independent_resource_generations<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = u64> + 'a {
        self.active
            .get(name)
            .into_iter()
            .chain(self.candidates.get(name))
            .chain(
                self.quarantine
                    .iter()
                    .filter(move |worker| worker.output == name),
            )
            .map(|worker| worker.ticket.request)
            .chain(self.recovery.group_generations(name))
            .chain(self.output_audio_generations(name))
    }

    fn presentation_cleanup_blockers(&self, name: &str) -> Vec<PresentationCleanupBlocker> {
        use PresentationCleanupBlocker::{GroupRoot, Independent, Member};

        let showing = self.owners(name).showing;
        if let Some(candidate) = self
            .desired_group_of(name)
            .and_then(|id| self.group_candidates.get(&id))
            .filter(|candidate| candidate.candidate_took_over())
        {
            // Until the group can confirm its first frames, it waits for the
            // replaced root and for displaced resources on all joined outputs.
            let mut blockers: Vec<_> = self
                .replaced_group_root(candidate)
                .map(GroupRoot)
                .into_iter()
                .collect();
            for (output, _) in candidate.shown_members() {
                blockers.extend(
                    self.independent_resource_generations(output)
                        .map(|request| Independent {
                            output: output.to_owned(),
                            request,
                        }),
                );
                blockers.extend(
                    self.groups_holding_output(output)
                        .filter(|group| group.process_id() != candidate.process_id())
                        .map(|group| Member {
                            output: output.to_owned(),
                            root: group.worker.ticket.request,
                        }),
                );
            }
            return blockers;
        }

        let (independent, group_root) = match showing {
            Some(Owner::Independent { ticket, .. }) => (Some(ticket.request), None),
            Some(Owner::Member { id, .. }) => (
                None,
                self.groups.get(id).map(|group| group.worker.ticket.request),
            ),
            // Nothing of ours shows (a queued launch is only ever a preparing
            // owner): the showing process's own failure path ends the debt.
            None | Some(Owner::Launch) => return Vec::new(),
        };
        self.independent_resource_generations(name)
            .filter(|&request| Some(request) != independent)
            .map(|request| Independent {
                output: name.to_owned(),
                request,
            })
            .chain(
                self.groups_holding_output(name)
                    .map(|group| group.worker.ticket.request)
                    .filter(|&root| Some(root) != group_root)
                    .map(|root| Member {
                        output: name.to_owned(),
                        root,
                    }),
            )
            .collect()
    }

    pub(super) fn release_presentation_cleanup(&mut self) {
        let cleared: Vec<_> = self
            .state
            .outputs
            .iter()
            .filter(|(_, output)| {
                !output.presentation_cleanup.is_empty()
                    && !output
                        .presentation_cleanup
                        .iter()
                        .any(|blocker| match blocker {
                            PresentationCleanupBlocker::Independent { output, request } => self
                                .independent_resource_generations(output)
                                .any(|held| held == *request),
                            PresentationCleanupBlocker::Member { output, root } => self
                                .groups_holding_output(output)
                                .any(|group| group.worker.ticket.request == *root),
                            PresentationCleanupBlocker::GroupRoot(root) => self
                                .groups
                                .values()
                                .any(|group| group.worker.ticket.request == *root),
                        })
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in cleared {
            if let Some(output) = self.state.outputs.get_mut(&name) {
                output.clear_recovery();
            }
        }
    }

    /// Only outputs whose removal fails emit a transaction at the accepted
    /// revision (decision `protocol/transaction-terminal-event`).
    pub(super) fn track_removal(&mut self, revision: u64, mut removal: super::OutputFailures) {
        self.settle_transactions();
        for (output, reason) in removal.failures {
            removal.workers.remove(&output);
            self.emit_removal_failure(output, revision, &reason);
        }
        for (output, workers) in removal.workers {
            self.rejections.removals.insert((revision, output), workers);
        }
    }

    pub(super) fn observe_removal_worker(&mut self, worker: &mut Worker) {
        if let Some(outcome) = worker.removal_outcome(&self.recovery) {
            self.complete_removal_worker(
                worker.ticket.request,
                outcome.as_ref().err().map(String::as_str),
            );
        }
    }

    /// The first failure ends the removal for this output, even if it has
    /// several retiring workers. A clean result releases only this generation.
    pub(super) fn complete_removal_worker(&mut self, request: u64, failure: Option<&str>) {
        let mut failed = Vec::new();
        self.rejections
            .removals
            .retain(|(revision, output), workers| {
                if workers.remove(&request) && failure.is_some() {
                    failed.push((*revision, output.clone()));
                    return false;
                }
                !workers.is_empty()
            });
        if let Some(reason) = failure {
            for (revision, output) in failed {
                self.emit_removal_failure(output, revision, reason);
            }
        }
    }

    fn emit_removal_failure(&mut self, output: String, revision: u64, reason: &str) {
        self.emit_one(
            output,
            protocol::TransactionPhase::Failed,
            revision,
            Some(bounded_message(reason)),
            Some(protocol::RejectedCode::ActivationFailed),
            None,
        );
    }

    /// The changes of `outputs` failed during presentation setup or removal
    /// and did not roll back. Each owing output gets `failed` with `code`
    /// and the revision of its change. `last_rejected` is left as it was.
    pub(super) fn fail_outputs(
        &mut self,
        outputs: &[String],
        code: protocol::RejectedCode,
        reason: &str,
    ) {
        for name in outputs {
            self.fail_output(name, code, reason);
        }
    }

    /// The session is over: no owed change can be shown, each ends `failed`
    /// and its output says why. The assignments stay desired and their
    /// launches wait for a display (decision
    /// `manager/compositor-loss-is-a-restart`).
    pub(super) fn fail_waiting_transactions(&mut self, reason: &str) {
        let owed: Vec<String> = self.rejections.owed.keys().cloned().collect();
        for name in &owed {
            let code = protocol::ProblemCode::LaunchFailed;
            if let Err(error) = self.state.failed(name, code, &bounded_message(reason)) {
                eprintln!("manager output {name}: recording that {reason}: {error:#}");
            }
        }
        self.fail_outputs(&owed, protocol::RejectedCode::ActivationFailed, reason);
    }

    /// Ends the failed audio cut's own transaction (decision `protocol/transaction-terminal-event`).
    pub(super) fn fail_cut_transaction(&mut self, name: &str, request: u64, reason: &str) {
        if let Some(worker) = self.candidates.get(name)
            && worker.ticket.request == request
            && let Some(revision) = worker.transaction_revision
            && self.rejections.owed(name) == Some(revision)
        {
            self.fail_output(name, protocol::RejectedCode::ActivationFailed, reason);
        }
    }

    /// A failed visual continuation also prevents any successor from launching.
    pub(super) fn fail_audio_handoff_transaction(
        &mut self,
        name: &str,
        handoff_revision: Option<u64>,
        reason: &str,
    ) {
        if let Some(revision) = self.rejections.owed(name) {
            if handoff_revision == Some(revision) {
                self.fail_output(name, protocol::RejectedCode::ActivationFailed, reason);
            } else {
                self.fail_recovery_blocked_commit(name, reason);
                let launch = self
                    .desired_group_of(name)
                    .map_or_else(|| Launch::Output(name.to_owned()), Launch::Group);
                if self.launches.contains(&launch) {
                    self.fail_recovery_blocked_launch(&launch);
                }
            }
        }
    }

    fn fail_output(&mut self, name: &str, code: protocol::RejectedCode, reason: &str) {
        // The event carries the revision of the change it ends.
        let Some(debt) = self.rejections.owed.remove(name) else {
            return;
        };
        self.settle_settings_output(name);
        self.emit_one(
            name.to_owned(),
            protocol::TransactionPhase::Failed,
            debt.revision,
            Some(bounded_message(reason)),
            Some(code),
            None,
        );
    }

    /// [`Self::fail_outputs`] for the outputs of process `subject`.
    pub(super) fn fail_transaction(
        &mut self,
        subject: &Subject,
        code: protocol::RejectedCode,
        reason: &str,
    ) {
        let outputs = self.subject_outputs(subject);
        self.fail_outputs(&outputs, code, reason);
    }

    #[cfg(test)]
    pub(super) fn assignment_committed(&mut self, name: &str, shown: &Assignment) {
        if self.desired.get(name) == Some(shown) {
            self.commit_transaction(name, protocol::Applied::FirstFrame);
        }
    }

    fn settle_settings_output(&mut self, name: &str) {
        self.rejections.settings.settle_output(name);
    }

    /// Saves the frame and drops a settled rollback target in the same Store write.
    fn persist_first_frame(
        &mut self,
        name: &str,
        ticket: Ticket,
        settles_change: bool,
    ) -> Result<()> {
        let config = self.state.next_config(name, ticket)?;
        let fallback = if settles_change && self.rejections.owes(name) {
            self.rejections.fallbacks.remove(name)
        } else {
            None
        };
        if let Err(error) = self.persist(Some(&config), true) {
            if let Some(fallback) = fallback
                && !self.uncertain
            {
                self.rejections.fallbacks.insert(name.to_owned(), fallback);
            }
            return Err(error);
        }
        self.state.committed(name, ticket)
    }

    /// A superseded handoff can finish without settling the newer revision.
    pub(super) fn commit_output_frame(&mut self, name: &str, worker: &Worker) -> Result<()> {
        let target = self.member_replacement_wanted(name, worker);
        self.finish_output_frame(
            name,
            worker.ticket,
            target.then_some(PresentationProcess::Independent(worker.ticket.request)),
        )
    }

    pub(super) fn commit_member_frame(
        &mut self,
        name: &str,
        ticket: Ticket,
        target_generation: Option<u64>,
    ) -> Result<()> {
        self.finish_output_frame(
            name,
            ticket,
            target_generation.map(PresentationProcess::Shared),
        )
    }

    fn finish_output_frame(
        &mut self,
        name: &str,
        ticket: Ticket,
        process: Option<PresentationProcess>,
    ) -> Result<()> {
        let settled = process.is_some_and(|process| !self.displaced_resources_held(name, process));
        self.persist_first_frame(name, ticket, settled)?;
        if settled {
            self.commit_transaction(name, protocol::Applied::FirstFrame);
        } else if let Some(process) = process
            && let Some(debt) = self.rejections.owed.get_mut(name)
        {
            debt.wait_for_cleanup(Some(process));
        }
        Ok(())
    }

    /// Simulates an already validated Shared first frame in CPU fixtures.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn shared_member_committed(&mut self, name: &str, shown: &Assignment) {
        if !self.pointer_needs_separate(shown) {
            self.assignment_committed(name, shown);
        }
    }

    /// [`Self::reject_outputs`] for the outputs of process `subject`.
    pub(super) fn reject_assignment(
        &mut self,
        subject: &Subject,
        code: protocol::RejectedCode,
        reason: &str,
    ) -> Result<bool> {
        let outputs = self.subject_outputs(subject);
        self.reject_outputs(&outputs, code, reason)
    }

    /// The process showing the new assignments of `outputs` failed before
    /// its first frame with `reason` (`code`: why). Each output whose armed
    /// fallback still describes the saved intent gets its previous
    /// assignment, enabled flag and any recovery requirement back (and
    /// `shared_processes` its previous value for a failed `set-settings`);
    /// the intent is saved under one new revision, the rejection of each restored
    /// output is recorded for status and every output of `outputs` that owes
    /// an event gets one `failed` with that revision; returns `true`.
    /// Otherwise (nothing armed, or later changes superseded it) nothing
    /// changes: `false`. A rollback that cannot be saved is the error, after
    /// the owed `failed` events were sent.
    pub(super) fn reject_outputs(
        &mut self,
        outputs: &[String],
        code: protocol::RejectedCode,
        reason: &str,
    ) -> Result<bool> {
        let current = self.desired_edit();
        let mut restore: Vec<(String, Fallback)> = Vec::new();
        for name in outputs {
            let Some(fallback) = self.rejections.fallbacks.remove(name) else {
                continue;
            };
            let superseded = current.assignments.get(name) != Some(&fallback.expected)
                || !self.enabled.contains(name);
            if !superseded {
                restore.push((name.clone(), fallback));
            }
        }
        // A refusal restores only the topology settings that required this
        // process. Later edits to unrelated settings are kept.
        let previous_manager = self.desktop.manager();
        let sharing = SettingsFallback::take_for(
            &mut self.rejections.settings.shared_processes,
            outputs,
            previous_manager.shared_processes,
        );
        let pointer = SettingsFallback::take_for(
            &mut self.rejections.settings.pointer,
            outputs,
            previous_manager.pointer,
        );
        if restore.is_empty() && sharing.is_none() && pointer.is_none() {
            return Ok(false);
        }
        let before = (
            self.shared_desired.clone(),
            self.desired.clone(),
            self.enabled.clone(),
            self.launches.clone(),
        );
        let topology_before = self.desired_topology();
        let shown_shared: BTreeSet<String> = self
            .groups
            .values()
            .flat_map(|group| group.shown_members().map(|(name, _)| name.to_owned()))
            .collect();
        let mut next = current;
        let mut enabled = self.enabled.clone();
        for (name, fallback) in &mut restore {
            match &fallback.previous {
                Some(assignment) => {
                    next.assignments.insert(name.clone(), assignment.clone());
                }
                None => {
                    next.assignments.remove(name);
                }
            }
            if fallback.enabled {
                enabled.insert(name.clone());
            } else {
                enabled.remove(name);
            }
            if let Some(recovery) = &mut fallback.recovery {
                recovery.swap_problems(
                    self.state
                        .outputs
                        .get_mut(name)
                        .expect("the blocked output still exists"),
                );
            }
        }
        // Restore the settings before planning the fallback topology.
        let mut manager = previous_manager;
        if let Some(sharing) = &sharing {
            manager.shared_processes = sharing.previous;
        }
        if let Some(pointer) = &pointer {
            manager.pointer = pointer.previous;
        }
        let saved = self.desktop.set_manager(manager);
        // The topology is the plan of the restored intent (decision
        // `shared/auto-topology`, transition 5): a failed merge leaves its
        // outputs separate again, each launched on its own; the processes
        // that keep their outputs follow the owed launches.
        // A blocked output keeps its enabled intent but is left out of
        // the rollback's launch plan until explicit recovery.
        let mut launchable = enabled.clone();
        for (name, fallback) in &restore {
            if fallback.recovery.is_some() {
                launchable.remove(name);
                self.launches.remove(&Launch::Output(name.clone()));
            }
        }
        // The plan still sees the refused topology whole: its new process with
        // a stopped member would pass for an old process of one output, which
        // keeps its id (decision `shared/no-candidate-without-output`).
        let next = self.planned(&next.assignments, &launchable);
        self.enabled = enabled;
        let saved = saved.and_then(|()| self.set_desired(&next));
        let saved = saved.and_then(|()| self.persist(None, self.runtime_active()));
        if let Err(error) = saved {
            if !self.uncertain {
                (
                    self.shared_desired,
                    self.desired,
                    self.enabled,
                    self.launches,
                ) = before;
                let _ = self.desktop.set_manager(previous_manager);
                for (name, fallback) in &mut restore {
                    if let Some(recovery) = &mut fallback.recovery {
                        recovery.swap_problems(
                            self.state.outputs.get_mut(name).expect(
                                "the blocked output still exists after a failed Store write",
                            ),
                        );
                    }
                }
            }
            // Nothing was rolled back, but the change failed all the same:
            // its owed terminal events are sent before the error goes up
            // (decision `protocol/transaction-terminal-event`).
            self.fail_outputs(outputs, code, reason);
            return Err(error.context("saving the rollback of a rejected assignment"));
        }
        let message = bounded_message(reason);
        eprintln!(
            "manager: assignment of {outputs:?} rejected before its first frame, previous assignment restored at revision {}: {message}",
            self.revision
        );
        // The outputs whose intent this rollback restored (their assignment,
        // or the setting that gave them this process) end with the
        // rollback's revision; any other output of the process that owes an
        // event ends with the accepted revision of its own change (review K3
        // NB1, decision `protocol/v2-without-groups`).
        let mut rolled: BTreeSet<String> = restore.iter().map(|(name, _)| name.clone()).collect();
        for fallback in [&sharing, &pointer].into_iter().flatten() {
            rolled.extend(
                outputs
                    .iter()
                    .filter(|name| fallback.outputs.contains(*name))
                    .cloned(),
            );
        }
        for name in &rolled {
            if self.rejections.owed.remove(name).is_none() {
                continue;
            }
            self.emit_one(
                name.clone(),
                protocol::TransactionPhase::Failed,
                self.revision,
                Some(message.clone()),
                Some(code),
                None,
            );
        }
        let others: Vec<String> = outputs
            .iter()
            .filter(|name| !rolled.contains(*name))
            .cloned()
            .collect();
        self.fail_outputs(&others, code, reason);
        // Apply the plan after saving the restored setting and assignments.
        for (name, fallback) in &mut restore {
            if let Some(recovery) = &mut fallback.recovery {
                self.recovery
                    .restore_blocked_episode(name, recovery.episode.take());
            }
        }
        let target = self.topology_of(&self.desired_edit(), &launchable);
        if let Err(error) =
            self.apply_topology(super::topology::diff_topology(&topology_before, &target))
        {
            eprintln!("manager: topology of the rollback of {outputs:?}: {error:#}");
        }
        // A topology Keep cannot tell whether an unchanged process actually
        // shows the restored assignment. In particular, a Shared member can
        // still show an output planned Separate while a candidate is pending.
        let pointer_outputs = launchable
            .iter()
            .filter(|name| {
                pointer.is_some()
                    && self.desired.get(*name).is_some_and(|assignment| {
                        assignment.pointer && self.assignment_pointer_use(assignment).takes()
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        for name in restore
            .iter()
            .map(|(name, _)| name)
            .chain(&shown_shared)
            .chain(&pointer_outputs)
        {
            match (topology_before.process_of(name), target.process_of(name)) {
                (
                    Some(super::topology::PlannedProcess::Separate { .. }),
                    Some(super::topology::PlannedProcess::Separate { .. }),
                ) => {
                    self.queue_output_launch(name);
                }
                (
                    Some(super::topology::PlannedProcess::Shared { id: before, .. }),
                    Some(super::topology::PlannedProcess::Shared { id, .. }),
                ) if before == id && !self.output_shown(name) => {
                    self.launches.insert(Launch::Group(id.clone()));
                }
                _ => {}
            }
        }
        for (name, fallback) in restore {
            self.rejections.rejected.insert(
                name,
                Rejected {
                    code,
                    project: fallback.expected.project.display().to_string(),
                    preset: fallback.expected.preset.clone(),
                    message: message.clone(),
                    revision: self.revision,
                    at: Instant::now(),
                },
            );
        }
        Ok(true)
    }

    /// Sends one terminal `transaction` event for `output` (decisions
    /// `protocol/transaction-terminal-event`, `protocol/v2-without-groups`).
    fn emit_one(
        &mut self,
        output: String,
        phase: protocol::TransactionPhase,
        revision: u64,
        message: Option<String>,
        code: Option<protocol::RejectedCode>,
        applied: Option<protocol::Applied>,
    ) {
        // A rollback can report its own revision. Track completion here
        // because the bounded outbox can evict events before apply returns.
        if let Some(restore) = &mut self.rejections.property_restore
            && revision >= restore.accepted
            && restore.outputs.remove(&output)
            && let Some(previous) = restore.debts.remove(&output)
        {
            let accepted = restore.accepted;
            self.emit_superseded(&output, previous.revision, accepted);
        }
        self.emit(protocol::Event::Transaction {
            output,
            phase,
            revision,
            message,
            code,
            applied,
        });
    }

    /// The first frame of the running generation of Shared process `id`
    /// (tests: the root's audio permit, `advance_group`).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_group_first_frame(&mut self, id: &str) {
        let shown: Vec<_> = self
            .groups
            .get(id)
            .map(|group| {
                group
                    .launched_members()
                    .filter(|(_, assignment)| self.generation_serves(&group.worker, assignment))
                    .map(|(output, assignment)| (output.to_owned(), assignment.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (name, assignment) in shown {
            self.shared_member_committed(&name, &assignment);
        }
    }
}
