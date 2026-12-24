//! Transition 1 of decision `shared/auto-topology`: outputs join a Shared
//! process, make-before-break when `shared/group-candidate-fit` allows it,
//! otherwise break-before-make.
//!
//! The topology is the manager's plan over the desired assignments
//! ([`Server::planned`]); the in-memory Shared document (`shared_desired`)
//! carries its groups, so the Shared runtime keys its processes by them. A
//! merge owes the group's launch; the launch (`launch_group`) starts a
//! candidate next to what the joining outputs show, and the candidate takes
//! them off their previous processes after its first frames (`RetiringOld`:
//! an independent worker retires, another group's member detaches). When
//! nothing is shown or two generations do not fit, the outputs leave first
//! and the process starts on free outputs.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use wlr_control::protocol::SeparateReason;

use super::super::Server;
use super::super::group_edit::{Desired, GroupEntry};
use super::super::group_runtime::output_owners::{GroupSlot, Owner};
use super::super::group_runtime::{
    GroupSwitch,
    transitions::{CommitTopology, group_retiring},
};
use super::super::topology::{
    Environment, PlannedProcess, ProjectFacts, RefusalCache, TopologyFacts, TopologyPlan,
    plan_topology,
};
use crate::config::{Assignment, power::ManagerPower, shared::GroupLimits};

/// What the topology plan is computed from, besides project content
/// ([`Server::topology_inputs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopologyInputs {
    desired: Desired,
    enabled: BTreeSet<String>,
    absent: BTreeSet<String>,
    shared_processes: bool,
    pointer: bool,
    shared_capability: bool,
    running_recipes: BTreeMap<String, Assignment>,
    refusal_cache: RefusalCache,
    blocked: BTreeMap<String, Option<Home>>,
}

/// The process an output shows or prepares its wallpaper in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Home {
    Separate(String),
    Shared(String),
}

/// Test seam: a planner instead of [`plan_topology`] on this thread, so the
/// transitions are tested without real projects.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::{Environment, TopologyPlan};
    use crate::config::Assignment;

    /// Whether the plan keeps `assignment` separate because a Shared process
    /// refused its content after preparing it (transition 7).
    pub(crate) type Refused<'a> = &'a dyn Fn(&Assignment) -> bool;

    type Planner =
        Box<dyn Fn(&BTreeMap<String, Assignment>, Environment, Refused<'_>) -> TopologyPlan>;

    thread_local! {
        static PLANNER: RefCell<Option<Planner>> = const { RefCell::new(None) };
        static RUNNING: RefCell<BTreeMap<String, Assignment>> =
            const { RefCell::new(BTreeMap::new()) };
    }

    /// The recipes of the running Shared processes the plan being made was
    /// given (`ProjectFacts::with_running`, review K1b-2): what a test
    /// planner reads to keep only them in their processes.
    #[cfg(target_os = "linux")]
    pub(crate) fn running() -> BTreeMap<String, Assignment> {
        RUNNING.with(|cell| cell.borrow().clone())
    }

    pub(super) fn set_running(running: &BTreeMap<String, Assignment>) {
        RUNNING.with(|cell| running.clone_into(&mut cell.borrow_mut()));
    }

    /// `planner` plans every topology on this thread.
    #[cfg(target_os = "linux")]
    pub(crate) fn plan_with(
        planner: impl Fn(&BTreeMap<String, Assignment>, Environment, Refused<'_>) -> TopologyPlan
        + 'static,
    ) {
        PLANNER.with(|cell| *cell.borrow_mut() = Some(Box::new(planner)));
    }

    pub(super) fn plan(
        assignments: &BTreeMap<String, Assignment>,
        environment: Environment,
        refused: Refused<'_>,
    ) -> Option<TopologyPlan> {
        PLANNER.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|planner| planner(assignments, environment, refused))
        })
    }
}

/// Outputs that no other shares a process with.
fn separate(outputs: Vec<String>) -> impl Iterator<Item = PlannedProcess> {
    outputs.into_iter().map(|output| PlannedProcess::Separate {
        output,
        reason: SeparateReason::Alone,
    })
}

impl Server {
    /// Absent outputs keep their process until their intent changes. After
    /// the last ticket is released, the live watch can tell us that a
    /// monitor is still connected even though its worker left the output.
    pub(crate) fn output_absent(&self, name: &str) -> bool {
        self.state.outputs.get(name).is_some_and(|output| {
            output.connection == crate::manager::Connection::Absent
                && (output.pending.is_some()
                    || output.candidate.is_some()
                    || self.seen_outputs.connected(name) != Some(true))
        })
    }

    /// Whether a Shared process refused the content of `assignment` after
    /// preparing it. A project that cannot be resolved has no planner key.
    pub(in crate::manager_runtime) fn refused(
        &self,
        assignment: &Assignment,
        facts: &ProjectFacts<'_>,
    ) -> bool {
        let cache = self.refusals.cache();
        !cache.is_empty()
            && facts
                .refusal_key(assignment)
                .is_some_and(|key| cache.refused(&key).is_some())
    }

    /// The desired state with `assignments` and the topology the manager
    /// plans for it (decision `shared/auto-topology`): its groups are the
    /// plan's Shared processes over the `enabled` outputs. The current
    /// topology is the plan's previous one, so outputs that do not change
    /// keep their process. A gone output (`Connection::Absent`) keeps the
    /// process it has (review F5b, decision `shared/merge-make-before-break`):
    /// a monitor going away and coming back changes nothing. A whole Shared
    /// process switching to the same recipe can take its waiting members
    /// along (decision `shared/group-candidate-absent-output`). An output that
    /// needs `recover` does not hold the others back ([`Self::topology_plan`]).
    pub(crate) fn planned(
        &self,
        assignments: &BTreeMap<String, Assignment>,
        enabled: &BTreeSet<String>,
    ) -> Desired {
        self.planned_with(
            assignments,
            enabled,
            self.desktop.manager(),
            &BTreeSet::new(),
        )
    }

    /// [`Self::planned`] with the settings a command proposes to commit and the
    /// outputs whose requirement it answers once it is accepted.
    pub(crate) fn planned_with(
        &self,
        assignments: &BTreeMap<String, Assignment>,
        enabled: &BTreeSet<String>,
        settings: ManagerPower,
        answered: &BTreeSet<String>,
    ) -> Desired {
        let groups = self
            .topology_plan(assignments, enabled, settings, answered)
            .processes
            .into_iter()
            .filter_map(|process| match process {
                PlannedProcess::Shared { id, outputs } => Some(GroupEntry {
                    id,
                    members: outputs,
                }),
                PlannedProcess::Separate { .. } => None,
            })
            .collect();
        Desired {
            assignments: assignments.clone(),
            groups,
        }
    }

    /// Everything [`Self::separate_reasons`] plans from, besides the content
    /// of the projects: the status memo replans only when it changes, so a
    /// snapshot of every loop iteration resolves no project.
    pub(crate) fn topology_inputs(&self) -> TopologyInputs {
        TopologyInputs {
            desired: self.desired_edit(),
            enabled: self.enabled.clone(),
            absent: self
                .state
                .outputs
                .keys()
                .filter(|name| self.output_absent(name))
                .cloned()
                .collect(),
            shared_processes: self.desktop.manager().shared_processes,
            pointer: self.desktop.manager().pointer,
            shared_capability: self.can_plan_shared(),
            running_recipes: self.running_recipes(),
            refusal_cache: self.refusals.cache().clone(),
            blocked: self
                .enabled
                .iter()
                .filter(|name| self.output_requires_recovery(name))
                .map(|name| (name.clone(), self.home(name)))
                .collect(),
        }
    }

    /// Why each output the plan in effect keeps on its own runs separately
    /// (`PlannedProcess::Separate::reason`; `status` → `process.reason`):
    /// the plan over the current intent, the topology in effect as its
    /// previous one, so it is the plan the manager runs.
    pub(crate) fn separate_reasons(&self) -> BTreeMap<String, SeparateReason> {
        let answered = BTreeSet::new();
        self.topology_plan(
            &self.desired,
            &self.enabled,
            self.desktop.manager(),
            &answered,
        )
        .processes
        .into_iter()
        .filter_map(|process| match process {
            PlannedProcess::Separate { output, reason } => Some((output, reason)),
            PlannedProcess::Shared { .. } => None,
        })
        .collect()
    }

    fn can_plan_shared(&self) -> bool {
        #[cfg(test)]
        if self.test_shared_planning {
            return true;
        }
        self.recovery.require_group_capability().is_ok()
    }

    /// The topology plan of `assignments` over the `enabled` outputs, with
    /// the current topology as the previous one.
    ///
    /// A Shared process launches only when none of its members needs `recover`.
    /// So one that is planned with such a member and others does without it
    /// (decision `shared/plan-around-blocked-outputs`): an empty member leaves
    /// the plan, one that still shows stays where it shows. A process whose
    /// every member needs `recover` stays planned and says so. `answered`: the
    /// outputs whose requirement the command being planned answers.
    fn topology_plan(
        &self,
        assignments: &BTreeMap<String, Assignment>,
        enabled: &BTreeSet<String>,
        settings: ManagerPower,
        answered: &BTreeSet<String>,
    ) -> TopologyPlan {
        let blocked: BTreeMap<&String, Option<Home>> = enabled
            .iter()
            .filter(|name| !answered.contains(*name) && self.output_requires_recovery(name))
            .map(|name| (name, self.home(name)))
            .collect();
        if blocked.is_empty() {
            return self.plan_outputs(assignments, enabled, settings);
        }
        let mut launchable = enabled.clone();
        loop {
            let mut plan = self.plan_outputs(assignments, &launchable, settings);
            let empty: Vec<String> = plan
                .processes
                .iter()
                .filter_map(|process| match process {
                    PlannedProcess::Shared { outputs, .. } => Some(outputs),
                    PlannedProcess::Separate { .. } => None,
                })
                .filter(|outputs| outputs.iter().any(|name| !blocked.contains_key(name)))
                .flatten()
                .filter(|name| blocked.get(name) == Some(&None))
                .cloned()
                .collect();
            if empty.is_empty() {
                self.keep_blocked_pictures(&mut plan, assignments, &blocked);
                return plan;
            }
            launchable.retain(|name| !empty.contains(name));
        }
    }

    fn home(&self, name: &str) -> Option<Home> {
        let owners = self.owners(name);
        match owners.showing.or(owners.preparing)? {
            Owner::Member { id, .. } => Some(Home::Shared(id.to_owned())),
            Owner::Independent { .. } => Some(Home::Separate(name.to_owned())),
            Owner::Launch => None,
        }
    }

    /// Splits each Shared process that has members to launch and `blocked`
    /// ones that show: these keep the process they show in, together with the
    /// members it already shows as planned, and the rest gets its own.
    fn keep_blocked_pictures(
        &self,
        plan: &mut TopologyPlan,
        assignments: &BTreeMap<String, Assignment>,
        blocked: &BTreeMap<&String, Option<Home>>,
    ) {
        let running = self.running_recipes();
        let facts = ProjectFacts::with_running(&self.groups);
        let mut ids = self.free_process_ids(plan);
        let mut processes = Vec::new();
        for process in std::mem::take(&mut plan.processes) {
            let PlannedProcess::Shared { id, outputs } = process else {
                processes.push(process);
                continue;
            };
            let homes: BTreeSet<&Home> = outputs
                .iter()
                .filter_map(|name| blocked.get(name)?.as_ref())
                .collect();
            if homes.is_empty() || outputs.iter().all(|name| blocked.contains_key(name)) {
                processes.push(PlannedProcess::Shared { id, outputs });
                continue;
            }
            let shows_as_planned = |name: &String| match self.home(name) {
                Some(Home::Shared(id)) => running
                    .get(&id)
                    .zip(assignments.get(name))
                    .is_none_or(|(shown, wanted)| facts.same_recipe(shown, wanted)),
                _ => false,
            };
            let mut parts: BTreeMap<Option<Home>, Vec<String>> = BTreeMap::new();
            for name in outputs {
                let home = match blocked.get(&name) {
                    Some(home) => home.clone(),
                    None => self
                        .home(&name)
                        .filter(|home| homes.contains(home) && shows_as_planned(&name)),
                };
                parts.entry(home).or_default().push(name);
            }
            let id_taken = parts.contains_key(&Some(Home::Shared(id.clone())));
            for (home, outputs) in parts {
                let id = match home {
                    Some(Home::Shared(home)) => home,
                    None if outputs.len() > 1 && !id_taken => id.clone(),
                    None if outputs.len() > 1 => ids.next().expect("ids never end"),
                    _ => {
                        processes.extend(separate(outputs));
                        continue;
                    }
                };
                processes.push(PlannedProcess::Shared { id, outputs });
            }
        }
        processes.sort_by(|a, b| a.first_output().cmp(b.first_output()));
        plan.processes = processes;
    }

    /// Internal ids that neither the current topology nor `plan` uses.
    fn free_process_ids(&self, plan: &TopologyPlan) -> impl Iterator<Item = String> + use<> {
        let mut used: BTreeSet<String> = self
            .desired_edit()
            .groups
            .iter()
            .map(|group| group.id.clone())
            .chain(self.groups.keys().cloned())
            .collect();
        used.extend(plan.processes.iter().filter_map(|process| match process {
            PlannedProcess::Shared { id, .. } => Some(id.clone()),
            PlannedProcess::Separate { .. } => None,
        }));
        (1_usize..)
            .map(|index| format!("auto-{index}"))
            .filter(move |id| !used.contains(id))
    }

    /// [`Self::topology_plan`] over outputs that can all launch.
    fn plan_outputs(
        &self,
        assignments: &BTreeMap<String, Assignment>,
        enabled: &BTreeSet<String>,
        settings: ManagerPower,
    ) -> TopologyPlan {
        let environment = Environment {
            shared_processes: settings.shared_processes,
            pointer: settings.pointer,
            shared_capability: self.can_plan_shared(),
        };
        let mut previous = self.desired_topology();
        let facts = ProjectFacts::with_running(&self.groups).with_pointer_memo(self);
        let mut switching_absent: BTreeSet<&str> = BTreeSet::new();
        if environment.shared_processes && environment.shared_capability {
            // A whole group's new recipe is planned with its waiting members
            // too. Otherwise even two compatible outputs would split as soon
            // as one changed wallpaper while its monitor was unplugged.
            for process in &previous.processes {
                let PlannedProcess::Shared { outputs, .. } = process else {
                    continue;
                };
                let mut absent = outputs
                    .iter()
                    .filter(|name| self.output_absent(name))
                    .peekable();
                if absent.peek().is_none() {
                    continue;
                }
                let Some(first) = outputs
                    .iter()
                    .find(|name| enabled.contains(*name) && !self.output_absent(name))
                    .and_then(|name| assignments.get(name))
                else {
                    continue;
                };
                if outputs.iter().all(|name| {
                    enabled.contains(name)
                        && assignments.get(name).is_some_and(|assignment| {
                            self.desired
                                .get(name)
                                .is_some_and(|current| current.project != assignment.project)
                                && facts.same_recipe(first, assignment)
                        })
                }) {
                    switching_absent.extend(absent.map(String::as_str));
                }
            }
        }
        let shown: BTreeMap<String, Assignment> = assignments
            .iter()
            .filter(|(name, _)| {
                enabled.contains(*name)
                    && (!self.output_absent(name) || switching_absent.contains(name.as_str()))
            })
            .map(|(name, assignment)| (name.clone(), assignment.clone()))
            .collect();
        #[cfg(test)]
        seam::set_running(&self.running_recipes());
        let refused = |assignment: &Assignment| self.refused(assignment, &facts);
        #[cfg(test)]
        if let Some(mut plan) = seam::plan(&shown, environment, &refused) {
            self.reserve_absent_members(&mut plan, assignments, enabled, settings);
            return plan;
        }
        let planned_ids: BTreeSet<String> = previous
            .processes
            .iter()
            .filter_map(|process| match process {
                PlannedProcess::Shared { id, .. } => Some(id.clone()),
                PlannedProcess::Separate { .. } => None,
            })
            .collect();
        // A plan can replace a process while its members still show. Keep
        // that process eligible for its old recipe until the handoff.
        for (id, group) in &self.groups {
            if planned_ids.contains(id) || group_retiring(group) {
                continue;
            }
            let outputs = group
                .shown_members()
                .filter(|(name, _)| {
                    matches!(
                        self.owners(name).showing,
                        Some(Owner::Member { id: owner, slot: GroupSlot::Running, .. })
                            if owner == id.as_str()
                    )
                })
                .map(|(name, _)| name.to_owned())
                .collect::<Vec<_>>();
            if !outputs.is_empty() {
                previous.processes.push(PlannedProcess::Shared {
                    id: id.clone(),
                    outputs,
                });
            }
        }
        let mut plan = plan_topology(&shown, &facts, environment, &refused, Some(&previous));
        self.reserve_absent_members(&mut plan, assignments, enabled, settings);
        plan
    }

    /// Keep the seats of gone members that were left out of the plan.
    /// If the plan fills any of those seats, its new members use a
    /// separate part (a process of their own when only one remains).
    fn reserve_absent_members(
        &self,
        plan: &mut TopologyPlan,
        assignments: &BTreeMap<String, Assignment>,
        enabled: &BTreeSet<String>,
        settings: ManagerPower,
    ) {
        let kept = self.kept_absent(assignments, enabled, settings);
        if kept.is_empty() {
            return;
        }
        let current = self.desired_edit();
        let mut ids = self.free_process_ids(plan);
        for (id, mut members) in kept {
            members.retain(|name| plan.process_of(name).is_none());
            if members.is_empty() {
                continue;
            }
            let Some(outputs) = plan.processes.iter_mut().find_map(|process| match process {
                PlannedProcess::Shared {
                    id: planned,
                    outputs,
                } if *planned == id => Some(outputs),
                _ => None,
            }) else {
                plan.processes.push(PlannedProcess::Shared {
                    id,
                    outputs: members,
                });
                continue;
            };
            let seats = GroupLimits::MAX_MEMBERS - members.len();
            let overflow = if outputs.len() > seats {
                let previous = current.group(&id);
                outputs
                    .sort_by_key(|name| previous.is_none_or(|group| !group.members.contains(name)));
                outputs.split_off(seats)
            } else {
                Vec::new()
            };
            outputs.extend(members);
            outputs.sort();
            match overflow.len() {
                0 => {}
                1 => plan.processes.extend(separate(overflow)),
                _ => {
                    let id = ids.next().expect("ids never end");
                    plan.processes.push(PlannedProcess::Shared {
                        id,
                        outputs: overflow,
                    });
                }
            }
        }
        plan.processes
            .sort_by(|a, b| a.first_output().cmp(b.first_output()));
    }

    /// The gone outputs (`Connection::Absent`) among the `enabled` ones that
    /// keep their Shared process, by internal group id (review F5b): a
    /// member of a planned process whose assignment is still the recipe the
    /// running process shows (or any, while it does not run yet). A gone
    /// output outside every process, or whose intent changed while it was
    /// gone, is planned separate: its own process waits for the monitor.
    fn kept_absent(
        &self,
        assignments: &BTreeMap<String, Assignment>,
        enabled: &BTreeSet<String>,
        settings: ManagerPower,
    ) -> BTreeMap<String, Vec<String>> {
        if !settings.shared_processes {
            return BTreeMap::new();
        }
        let recipe = |assignment: &Assignment| {
            let mut assignment = assignment.clone();
            assignment.output.clear();
            assignment.fps = 0;
            assignment.fps_mode = wlr_platform::FpsMode::Cap;
            assignment.power = crate::config::power::OutputPower::default();
            assignment
        };
        let current = self.desired_edit();
        let running = self.running_recipes();
        let mut kept: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, assignment) in assignments {
            if !enabled.contains(name) || !self.output_absent(name) {
                continue;
            }
            let Some(group) = current.group_of(name) else {
                continue;
            };
            if crate::pointer_input::pointer_enabled(settings.pointer, assignment.pointer)
                && self.assignment_pointer_use(assignment).exclusive()
            {
                continue;
            }
            let same = current
                .assignments
                .get(name)
                .into_iter()
                .chain(running.get(&group.id))
                .any(|shown| recipe(shown) == recipe(assignment));
            if same {
                kept.entry(group.id.clone()).or_default().push(name.clone());
            }
        }
        kept
    }

    /// The topology of `desired` over the `enabled` outputs, gone ones too
    /// (they keep their process, review F5b): its groups, every other such
    /// output separate.
    pub(crate) fn topology_of(
        &self,
        desired: &Desired,
        enabled: &BTreeSet<String>,
    ) -> TopologyPlan {
        let shown = |name: &String| enabled.contains(name);
        let mut processes: Vec<PlannedProcess> = desired
            .groups
            .iter()
            .filter(|group| group.members.iter().any(shown))
            .map(|group| PlannedProcess::Shared {
                id: group.id.clone(),
                outputs: group
                    .members
                    .iter()
                    .filter(|name| shown(name))
                    .cloned()
                    .collect(),
            })
            .collect();
        let reason = if self.desktop.manager().shared_processes {
            SeparateReason::Alone
        } else {
            SeparateReason::Disabled
        };
        processes.extend(
            desired
                .assignments
                .keys()
                .filter(|name| shown(name) && desired.group_of(name).is_none())
                .map(|name| PlannedProcess::Separate {
                    output: name.clone(),
                    reason: reason.clone(),
                }),
        );
        TopologyPlan { processes }
    }

    /// The topology in effect: the plan the current desired state carries.
    pub(crate) fn desired_topology(&self) -> TopologyPlan {
        self.topology_of(&self.desired_edit(), &self.enabled)
    }

    /// `outputs` join the Shared process of internal group `into` (new or
    /// running; transition 1). The process's launch is owed; it starts a
    /// candidate next to what the outputs show and takes them off their
    /// previous processes after its first frames (`launch_group`,
    /// `RetiringOld`). Break-before-make (nothing to keep, or two generations
    /// do not fit): the outputs leave their previous processes now and the
    /// process starts once they are free. A running `into` whose generation
    /// must change is retired or replaced by its own reconcile.
    pub(in crate::manager_runtime) fn apply_merge(
        &mut self,
        into: &str,
        outputs: &[String],
    ) -> Result<()> {
        // A rollback can put a member back in the process that still shows
        // its assignment. There is no handoff to start for that member.
        if outputs.iter().all(|name| {
            matches!(
                self.owners(name).showing,
                Some(Owner::Member { id, slot: GroupSlot::Running, .. }) if id == into
            ) && self
                .desired
                .get(name)
                .is_some_and(|assignment| self.group_member_shows(name, assignment))
        }) {
            return Ok(());
        }
        if !self.queue_group_launch(into) {
            return Ok(());
        }
        // The owed launch will choose its switch once the withdrawn output
        // has completed its handoff. Even a merge that cannot fit must wait.
        if outputs.iter().any(|name| {
            self.candidates
                .get(name)
                .is_some_and(|worker| self.completing_audio_visual_handoff(name, worker.ticket))
        }) {
            return Ok(());
        }
        match self.merge_switch(into, outputs) {
            GroupSwitch::MakeBeforeBreak => Ok(()),
            GroupSwitch::BreakBeforeMake => self.release_displaced(into, outputs),
        }
    }

    /// Applies the accepted settings globally. A change in Shared topology
    /// uses the same durable commit as an apply carrying manager settings.
    pub(in crate::manager_runtime) fn commit_settings(
        &mut self,
        conn: &mut super::super::control::ControlConn<'_>,
        config: &serde_json::Value,
    ) -> Result<()> {
        let Some(next) = crate::config::power::ManagerPower::from_document(config)? else {
            return conn.finish(self);
        };
        let previous = self.desktop.manager();
        if next.shared_processes == previous.shared_processes && next.pointer == previous.pointer {
            if next != previous {
                self.persist_with_manager(next, self.runtime_active())?;
            }
            return conn.finish(self);
        }
        let current = self.desired_edit();
        let work = self.prepare_desired_with_settings(
            CommitTopology::Assignments(&current.assignments),
            self.enabled.clone(),
            &super::super::group_runtime::Intent {
                touched: BTreeSet::new(),
                again: BTreeSet::new(),
                start: true,
            },
            Some(next),
            None,
            &BTreeSet::new(),
        )?;
        conn.finish_before_worker_io(self, work)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/manager/topology_merge.rs"]
mod tests;
