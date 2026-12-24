//! The topology plan: which outputs share one Shared process and which run
//! separately (decision `shared/auto-topology`).
//!
//! The plan is a pure function of the desired assignments, facts about their
//! content, the environment and the refusal cache. It is never saved as
//! intent: the manager recomputes it, and the Shared runtime keys its
//! processes by the plan's groups (`Subject::Group`, scope `@shared:<id>`).
//!
//! [`diff_topology`] turns two plans into [`TopologyAction`]s that
//! `manager_topology_apply.rs` dispatches (K2a merges, K2b detaches).
use std::collections::{BTreeMap, BTreeSet};

use wlr_control::protocol::SeparateReason;

use super::Server;
use super::group_runtime::{GroupWorker, transitions::group_retiring};
use super::topology_refusals::resolved_refusal_key;
use crate::config::{
    Assignment,
    shared::{self, GroupLimits},
};

/// What the planner needs to know about content, without preparing it.
pub(crate) trait TopologyFacts {
    /// Whether this assignment can share a process with its effective pointer setting.
    fn shareable(
        &self,
        assignment: &Assignment,
        global_pointer: bool,
    ) -> Result<(), SeparateReason>;

    /// The key used to look up a post-prepare refusal for resolved content.
    fn refusal_key(&self, _assignment: &Assignment) -> Option<RefusalKey> {
        None
    }

    /// Whether two shareable assignments have the same effective recipe
    /// (`compatible_recipe`): one process can show both.
    fn same_recipe(&self, first: &Assignment, other: &Assignment) -> bool;

    /// Whether two assignments show the same wallpaper, whatever their
    /// recipe: what tells `recipe-differs` from `alone`.
    fn same_wallpaper(&self, first: &Assignment, other: &Assignment) -> bool {
        first.project == other.project
    }

    /// The recipe the running Shared process `id` shows now, represented by
    /// one of its members' assignments.
    fn running_recipe(&self, _id: &str) -> Option<Assignment> {
        None
    }

    /// Whether the running process can take the new class of assignments via
    /// live properties on its full member set.
    fn can_update_recipe_live(&self, _id: &str, _class: &[&Assignment]) -> bool {
        false
    }
}

/// Environment of the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Environment {
    /// `manager.shared_processes`.
    pub(crate) shared_processes: bool,
    /// The manager-wide pointer switch.
    pub(crate) pointer: bool,
    /// The installation can run Shared processes (`delegated-v1`,
    /// `require_group_capability`).
    pub(crate) shared_capability: bool,
}

/// Key of a post-prepare refusal for an effective recipe and its content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct RefusalKey(pub(crate) String);

/// Content a Shared process refused after preparing it (transition 7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RefusalCache {
    pub(crate) keys: BTreeSet<RefusalKey>,
}

/// One planned display process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlannedProcess {
    /// One Shared process for these outputs (1..=4, in name order), keyed
    /// by the internal group id. A new one has at least two; one output is
    /// what is left of a running process (review K2b-1).
    Shared { id: String, outputs: Vec<String> },
    /// A process of its own, and why it is not shared.
    Separate {
        output: String,
        reason: SeparateReason,
    },
}

/// The manager's topology: every enabled output with an assignment in
/// exactly one planned process. An internal id names one process and an output
/// has one place: neither can be written twice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TopologyPlan {
    shared: SharedProcesses,
    separate: BTreeMap<String, SeparateReason>,
}

/// The outputs of each Shared process by its internal group id.
pub(crate) type SharedProcesses = BTreeMap<String, BTreeSet<String>>;

impl TopologyPlan {
    /// Moves the outputs of `process` into it from wherever the plan had them.
    /// A Shared process whose id the plan has already takes them in.
    pub(crate) fn put(&mut self, process: PlannedProcess) {
        match process {
            PlannedProcess::Shared { id, outputs } => {
                for output in outputs {
                    self.take(&output);
                    self.shared.entry(id.clone()).or_default().insert(output);
                }
            }
            PlannedProcess::Separate { output, reason } => {
                self.take(&output);
                self.separate.insert(output, reason);
            }
        }
    }

    fn take(&mut self, output: &str) {
        self.separate.remove(output);
        self.shared.retain(|_, outputs| {
            outputs.remove(output);
            !outputs.is_empty()
        });
    }

    pub(crate) fn shared(&self) -> &SharedProcesses {
        &self.shared
    }

    /// The processes in the order of their first outputs.
    pub(crate) fn processes(&self) -> Vec<PlannedProcess> {
        let shared = self
            .shared
            .iter()
            .map(|(id, outputs)| PlannedProcess::Shared {
                id: id.clone(),
                outputs: outputs.iter().cloned().collect(),
            });
        let separate = self
            .separate
            .iter()
            .map(|(output, reason)| PlannedProcess::Separate {
                output: output.clone(),
                reason: reason.clone(),
            });
        let mut processes: Vec<_> = shared.chain(separate).collect();
        processes.sort_by(|a, b| a.first_output().cmp(b.first_output()));
        processes
    }

    /// The planned process of `output`.
    pub(crate) fn process_of(&self, output: &str) -> Option<PlannedProcess> {
        self.processes().into_iter().find(|process| match process {
            PlannedProcess::Shared { outputs, .. } => outputs.iter().any(|name| name == output),
            PlannedProcess::Separate { output: name, .. } => name == output,
        })
    }
}

impl FromIterator<PlannedProcess> for TopologyPlan {
    fn from_iter<I: IntoIterator<Item = PlannedProcess>>(processes: I) -> Self {
        let mut plan = Self::default();
        for process in processes {
            plan.put(process);
        }
        plan
    }
}

/// Plans the topology of `assignments` (the enabled outputs to show), in
/// name order (decision `shared/auto-topology`).
///
/// An output runs separately when the setting is off, the installation has
/// no Shared capability, its content cannot be shared
/// ([`TopologyFacts::shareable`]), `refused` names it (the post-prepare
/// refusal cache, transition 7), or no other output has the same recipe.
/// The one output left of a running Shared process
/// keeps that process (`Shared` of one, same id) unless one of the other
/// reasons applies. Outputs with the same recipe share
/// processes of at most [`GroupLimits::MAX_MEMBERS`]: `n` of them make
/// `ceil(n / 4)` parts as even as possible, filled in name order, so no part
/// is left alone (5 → 3 + 2). A part keeps the internal id of the `previous`
/// Shared process it overlaps most (ties: the smaller id); a new part takes
/// the smallest free `auto-N` that no previous process uses. The plan is a
/// function of its inputs: the same inputs give the same plan, and planning
/// again with the result as `previous` gives it back.
pub(crate) fn plan_topology(
    assignments: &BTreeMap<String, Assignment>,
    facts: &dyn TopologyFacts,
    environment: Environment,
    refused: &dyn Fn(&Assignment) -> bool,
    previous: &SharedProcesses,
) -> TopologyPlan {
    let mut processes = Vec::new();
    // Recipe classes of the shareable outputs, each in name order.
    let mut classes: Vec<Vec<&Assignment>> = Vec::new();
    for (output, assignment) in assignments {
        let reason = if !environment.shared_processes {
            Some(SeparateReason::Disabled)
        } else if !environment.shared_capability {
            Some(SeparateReason::NoDelegation)
        } else if let Err(reason) = facts.shareable(assignment, environment.pointer) {
            Some(reason)
        } else if refused(assignment) {
            Some(SeparateReason::RefusedAfterPrepare)
        } else {
            None
        };
        if let Some(reason) = reason {
            processes.push(PlannedProcess::Separate {
                output: output.clone(),
                reason,
            });
            continue;
        }
        match classes
            .iter_mut()
            .find(|class| facts.same_recipe(class[0], assignment))
        {
            Some(class) => class.push(assignment),
            None => classes.push(vec![assignment]),
        }
    }
    // A member can stay with the running recipe. Changing that recipe live
    // requires every member to want the same new one.
    let stays = |id: &str, outputs: &BTreeSet<String>, class: &[&Assignment]| {
        facts.running_recipe(id).is_none_or(|running| {
            facts.same_recipe(&running, class[0])
                || (outputs
                    .iter()
                    .all(|output| class.iter().any(|assignment| assignment.output == *output))
                    && facts.can_update_recipe_live(id, class))
        })
    };
    // Slots of the new Shared processes: per recipe class of two outputs or
    // more, ceil(n / 4) slots as even as possible.
    struct Slot {
        class: usize,
        size: usize,
        id: Option<String>,
        outputs: Vec<String>,
    }
    let mut slots: Vec<Slot> = Vec::new();
    let mut lone: Vec<(&Assignment, SeparateReason)> = Vec::new();
    for (index, class) in classes.iter().enumerate() {
        // A new Shared process takes two outputs at least; a runtime group
        // of one (`GroupLimits::MIN_MEMBERS`, K2b) is only what is left of a
        // running one (`previous`).
        if class.len() < 2 {
            for assignment in class {
                // Another output shows the same wallpaper with another
                // recipe, or none shows it.
                let reason = if assignments.values().any(|other| {
                    other.output != assignment.output && facts.same_wallpaper(assignment, other)
                }) {
                    SeparateReason::RecipeDiffers
                } else {
                    SeparateReason::Alone
                };
                lone.push((assignment, reason));
            }
            continue;
        }
        let count = class.len().div_ceil(GroupLimits::MAX_MEMBERS);
        let (size, extra) = (class.len() / count, class.len() % count);
        for slot in 0..count {
            slots.push(Slot {
                class: index,
                size: size + usize::from(slot < extra),
                id: None,
                outputs: Vec::new(),
            });
        }
    }
    // A running process keeps the members that stay with it, the most kept
    // first: each claims the largest free slot of their class and keeps as
    // many of them as it holds, in name order (review K1b-3), so a new
    // output joins without moving a kept one.
    let mut claims: Vec<(Vec<String>, &String, usize, bool)> = Vec::new();
    for (index, class) in classes.iter().enumerate() {
        if class.len() < 2 {
            continue;
        }
        for (id, outputs) in previous {
            let kept: Vec<String> = class
                .iter()
                .filter(|assignment| outputs.contains(&assignment.output))
                .map(|assignment| assignment.output.clone())
                .collect();
            if !kept.is_empty() && stays(id, outputs, class) {
                let running = facts.running_recipe(id).is_some();
                claims.push((kept, id, index, running));
            }
        }
    }
    claims.sort_by(|a, b| {
        b.0.len()
            .cmp(&a.0.len())
            // A queued plan and a showing process can overlap the same
            // outputs. Keep the showing process if it can serve the recipe.
            .then(b.3.cmp(&a.3))
            .then(a.1.cmp(b.1))
            .then(a.2.cmp(&b.2))
    });
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut placed: BTreeSet<String> = BTreeSet::new();
    for (mut kept, id, class, _) in claims {
        if taken.contains(id.as_str()) {
            continue;
        }
        kept.retain(|output| !placed.contains(output));
        if kept.is_empty() {
            continue;
        }
        // The first of the largest free slots of the class.
        let free = |slot: &Slot| slot.class == class && slot.id.is_none();
        let Some(size) = slots
            .iter()
            .filter(|slot| free(slot))
            .map(|slot| slot.size)
            .max()
        else {
            continue;
        };
        let Some(slot) = slots
            .iter_mut()
            .find(|slot| free(slot) && slot.size == size)
        else {
            continue;
        };
        taken.insert(id.clone());
        slot.id = Some(id.clone());
        for output in kept.into_iter().take(slot.size) {
            placed.insert(output.clone());
            slot.outputs.push(output);
        }
    }
    // Every other output of a class fills its slots in name order.
    for (index, class) in classes.iter().enumerate() {
        if class.len() < 2 {
            continue;
        }
        for assignment in class {
            if placed.contains(&assignment.output) {
                continue;
            }
            let slot = slots
                .iter_mut()
                .find(|slot| slot.class == index && slot.outputs.len() < slot.size)
                .expect("the slots of a class hold all of its outputs");
            slot.outputs.push(assignment.output.clone());
        }
    }
    let mut next = 1_usize;
    for slot in slots {
        let id = slot.id.unwrap_or_else(|| {
            loop {
                let candidate = format!("auto-{next}");
                next += 1;
                if !previous.contains_key(&candidate) && !taken.contains(&candidate) {
                    taken.insert(candidate.clone());
                    break candidate;
                }
            }
        });
        let mut outputs = slot.outputs;
        outputs.sort();
        processes.push(PlannedProcess::Shared { id, outputs });
    }
    // The one output left of a running Shared process keeps it (review K2b-1)
    // when it fits its recipe. A plan for a group that never ran cannot
    // shrink into a singleton, though an existing singleton keeps its id.
    for (assignment, reason) in lone {
        let output = assignment.output.clone();
        let kept = previous
            .iter()
            .filter(|(id, outputs)| {
                outputs.contains(&output)
                    && !taken.contains(id.as_str())
                    && (outputs.len() == 1 || facts.running_recipe(id).is_some())
                    && stays(id, outputs, &[assignment])
            })
            .min_by_key(|(id, _)| facts.running_recipe(id).is_none());
        match kept {
            Some((id, _)) => {
                taken.insert(id.clone());
                processes.push(PlannedProcess::Shared {
                    id: id.clone(),
                    outputs: vec![output],
                });
            }
            None => processes.push(PlannedProcess::Separate { output, reason }),
        }
    }
    processes.into_iter().collect()
}

impl PlannedProcess {
    /// The first output of the process in name order.
    pub(crate) fn first_output(&self) -> &str {
        match self {
            Self::Shared { outputs, .. } => outputs.first().map_or("", String::as_str),
            Self::Separate { output, .. } => output,
        }
    }
}

/// One step from the running topology to a target plan (decision
/// `shared/auto-topology`). K2a carries `Merge` out, K2b `Detach`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TopologyAction {
    /// A planned process runs as planned: nothing to do.
    Keep(PlannedProcess),
    /// A separate process for an output that runs nowhere yet.
    Launch(PlannedProcess),
    /// `outputs` join the Shared process of internal group `into`: a new
    /// one, or a running one that gains them (transition 1). Once the
    /// process shows them, the handler takes them off their previous
    /// processes: a previous Shared process shrinks (or retires when empty),
    /// a previous separate one retires.
    Merge { into: String, outputs: Vec<String> },
    /// `output` leaves the running Shared process `process` for a process
    /// of its own (make-before-break; launching it is part of the detach);
    /// the others keep running (transition 2). Taking off the last output
    /// retires the process.
    Detach { process: String, output: String },
    /// `output` leaves the running Shared process `process` for no process
    /// at all (stopped, its assignment removed, forgotten) while the process
    /// keeps running for the others (review K1-2). Taking off the last
    /// output retires the process.
    Release { process: String, output: String },
    /// A running process none of whose outputs the target shows.
    Retire(PlannedProcess),
}

/// The steps from `current` (what runs) to `target`, in order: every
/// `Detach` and `Release` first, then `Keep`, `Launch` and `Merge` in the
/// target's order, then `Retire`. An output moves once: to a process of its own by `Detach`,
/// into a Shared process by `Merge` (from wherever it ran), never both.
pub(crate) fn diff_topology(current: &TopologyPlan, target: &TopologyPlan) -> Vec<TopologyAction> {
    let mut actions = Vec::new();
    let mut retires = Vec::new();
    let targets = target.processes();
    let now = current.processes();
    for process in &now {
        let outputs: Vec<&String> = match process {
            PlannedProcess::Shared { outputs, .. } => outputs.iter().collect(),
            PlannedProcess::Separate { output, .. } => vec![output],
        };
        if outputs
            .iter()
            .all(|output| target.process_of(output).is_none())
        {
            retires.push(TopologyAction::Retire(process.clone()));
            continue;
        }
        if let PlannedProcess::Shared { id, outputs } = process {
            for output in outputs {
                match target.process_of(output) {
                    Some(PlannedProcess::Separate { .. }) => {
                        actions.push(TopologyAction::Detach {
                            process: id.clone(),
                            output: output.clone(),
                        });
                    }
                    // Shown nowhere while the process keeps running.
                    None => actions.push(TopologyAction::Release {
                        process: id.clone(),
                        output: output.clone(),
                    }),
                    Some(PlannedProcess::Shared { .. }) => {}
                }
            }
        }
    }
    for process in &targets {
        match process {
            PlannedProcess::Separate { output, .. } => match current.process_of(output) {
                Some(PlannedProcess::Separate { .. }) => {
                    actions.push(TopologyAction::Keep(process.clone()));
                }
                // The detach gives it a process of its own.
                Some(PlannedProcess::Shared { .. }) => {}
                None => actions.push(TopologyAction::Launch(process.clone())),
            },
            PlannedProcess::Shared { id, outputs } => {
                let running = current.shared().get(id);
                let joining: Vec<String> = outputs
                    .iter()
                    .filter(|output| running.is_none_or(|now| !now.contains(*output)))
                    .cloned()
                    .collect();
                if joining.is_empty() {
                    actions.push(TopologyAction::Keep(process.clone()));
                } else {
                    actions.push(TopologyAction::Merge {
                        into: id.clone(),
                        outputs: joining,
                    });
                }
            }
        }
    }
    actions.extend(retires);
    actions
}

/// [`TopologyFacts`] of real projects, with cached resolution for recipe
/// comparisons and access to the assignments of running Shared members.
#[derive(Default)]
pub(crate) struct ProjectFacts<'runtime> {
    /// Each assignment resolved once (a member's running and next assignment
    /// are two entries).
    resolved: std::cell::RefCell<
        Vec<(
            Assignment,
            Option<std::rc::Rc<wlr_content::ResolvedProject>>,
        )>,
    >,
    running: Option<&'runtime BTreeMap<String, GroupWorker>>,
    pointer_memo: Option<&'runtime Server>,
    /// Outputs a Shared process failed for: alone until their next try.
    alone: BTreeSet<String>,
}

impl<'runtime> ProjectFacts<'runtime> {
    /// Facts with the assignments of the running Shared generations.
    pub(super) fn with_running(running: &'runtime BTreeMap<String, GroupWorker>) -> Self {
        Self {
            running: Some(running),
            ..Self::default()
        }
    }

    /// Reuses pointer analysis between planning and independent worker launches.
    pub(super) fn with_pointer_memo(mut self, server: &'runtime Server) -> Self {
        self.pointer_memo = Some(server);
        self
    }

    pub(super) fn with_alone(mut self, alone: &BTreeSet<String>) -> Self {
        self.alone.clone_from(alone);
        self
    }

    fn running_group(&self, id: &str) -> Option<&GroupWorker> {
        self.running?.get(id).filter(|group| !group_retiring(group))
    }

    fn resolve(
        &self,
        assignment: &Assignment,
    ) -> Option<std::rc::Rc<wlr_content::ResolvedProject>> {
        let mut resolved = self.resolved.borrow_mut();
        if let Some((_, source)) = resolved.iter().find(|(known, _)| known == assignment) {
            return source.clone();
        }
        let source = crate::project_selection::resolve_assignment(assignment)
            .ok()
            .map(std::rc::Rc::new);
        resolved.push((assignment.clone(), source.clone()));
        source
    }
}

impl TopologyFacts for ProjectFacts<'_> {
    fn shareable(
        &self,
        assignment: &Assignment,
        global_pointer: bool,
    ) -> Result<(), SeparateReason> {
        if self.alone.contains(&assignment.output) {
            return Err(SeparateReason::SharedProcessFailed);
        }
        // A project that does not resolve does not run at all; it is not
        // shared either.
        let source = self
            .resolve(assignment)
            .ok_or(SeparateReason::UnsupportedKind)?;
        let admission = match self.pointer_memo {
            Some(server) => shared::shareable_with(assignment, &source, global_pointer, || {
                server.pointer_analysis(assignment, || {
                    crate::pointer_input::content_pointer_use(&source, assignment.assets.as_deref())
                })
            }),
            None => shared::shareable(assignment, &source, global_pointer),
        };
        admission.map_err(|refusal| {
            SeparateReason::from_code(refusal.code)
                .expect("Shared admission produces a defined SeparateReason code")
        })
    }

    fn refusal_key(&self, assignment: &Assignment) -> Option<RefusalKey> {
        self.resolve(assignment)
            .map(|source| resolved_refusal_key(assignment, &source))
    }

    fn running_recipe(&self, id: &str) -> Option<Assignment> {
        self.running_group(id)?
            .shown_members()
            .next()
            .map(|(_, assignment)| assignment.clone())
    }

    fn can_update_recipe_live(&self, id: &str, class: &[&Assignment]) -> bool {
        self.running_group(id)
            .zip(self.pointer_memo)
            .is_some_and(|(group, server)| group.takes_live_recipe(server, class))
    }

    fn same_recipe(&self, first: &Assignment, other: &Assignment) -> bool {
        match (self.resolve(first), self.resolve(other)) {
            (Some(source), Some(candidate)) => {
                crate::config::shared::same_recipe(first, &source, other, &candidate)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/topology.rs"]
mod tests;
