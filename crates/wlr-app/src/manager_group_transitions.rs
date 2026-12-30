//! Phase B of Shared group control (decisions `groups/typed-refusal-codes-with-hints`, `groups/running-change-internal-action`, `groups/live-applied-settings`, `groups/fps-lowering-member-display-limit`, `groups/property-commands-target-group`, `groups/apply-with-groups-merges-saved`, `groups/desired-sole-assignment-source`, `groups/removed-member-releases-own-output`, `groups/root-receives-own-group-only`, `groups/multiple-groups-alongside-independent`, `groups/status-transition-reconfiguring`, `groups/deferred-start-error`, `groups/sound-error-during-stop-not-failure`, `groups/new-output-beside-group-is-addition`, `audio/script-disabled-layer-starts-silent`): the manager moves the
//! running state to an accepted desired state by itself.
//!
//! Accepted changes that move or replace a Shared group use [`Server::reconcile`].
//!
//! * a running group whose next common assignment differs only in fields a
//!   running process takes live (power policies, a lower `cap` fps, user
//!   properties routed in place) keeps running and gets the change;
//! * a member removed from a running group detaches alone, its siblings keep
//!   running;
//! * anything else (another wallpaper, a new member, audio, a group that
//!   runs without sound) needs a new generation — a [`Launch`] the manager
//!   owes, not a refusal. The path is [`Server::group_switch`] (decision
//!   `shared/group-make-before-break`): usually a candidate generation
//!   prepares next to the running one, which keeps showing until the
//!   candidate's first frames; when two generations do not fit, or after a
//!   resource failure of the candidate, the running generation retires with
//!   the ordinary member stop first and the new one starts when it is gone;
//! * before the handoff a newer command or a stop can retire the candidate,
//!   keeping the running generation and its picture as the rollback target;
//!   after the handoff a stop detaches the selected candidate members;
//! * independent outputs next to groups start, or wait for the group member
//!   that still holds their output.
//!
//! Pending launches are visible in status as `transition: reconfiguring`.
use super::super::attempt::ProcessEnd;
use super::super::leave::{Claim, Leave, NoRoom};
use super::output_owners::{GroupSlot, IndependentSlot, OutputOwners, Owner};
use super::*;
use crate::manager_runtime::attempt::Asked;
use crate::manager_runtime::group_edit::Desired;

/// Longest wait of a Shared launch behind a retiring root: the members'
/// detach deadline, the root's stop grace, one SIGKILL retry and the reap.
const GROUP_SUCCESSOR_WAIT: Duration = MEMBER_DETACH_GRACE
    .saturating_add(WORKER_STOP_GRACE)
    .saturating_add(WORKER_KILL_RETRY_DELAY)
    .saturating_add(ESCALATION_REAP);
// The root of a self-retiring generation is stopped at the detach deadline
// and killed after its stop grace. The wait must end after that kill, its
// retry and the reap, or a root that SIGKILL does take still fails the launch.
const _: () = assert!(
    GROUP_SUCCESSOR_WAIT.as_millis()
        > MEMBER_DETACH_GRACE.as_millis()
            + WORKER_STOP_GRACE.as_millis()
            + WORKER_KILL_RETRY_DELAY.as_millis()
);

/// A launch the manager owes after an accepted change. It starts as soon as
/// what it needs is free: the outputs, the previous generation's process,
/// scope and audio (decision `groups/running-change-internal-action`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Launch {
    /// The desired group with this id, its enabled members.
    Group(String),
    /// The independent desired assignment of this output.
    Output(String),
}

/// What an accepted command asks of the outputs it names.
pub(crate) struct Intent {
    /// Outputs whose intent the command (re)asserts or changes.
    pub(crate) touched: BTreeSet<String>,
    /// Those that need `recover` and are chosen again with the assignment they
    /// have (`Server::chosen_again`).
    pub(crate) again: BTreeSet<String>,
    /// Whether the touched, enabled outputs must run afterwards.
    pub(crate) start: bool,
    /// What the user asked of them.
    pub(crate) asked: Asked,
    /// Outputs of `touched` the user chose a wallpaper for, whatever was asked
    /// about the others.
    pub(crate) chosen: BTreeSet<String>,
}

fn reconciliation_outputs(previous: &Desired, next: &Desired, intent: &Intent) -> BTreeSet<String> {
    let mut touched = intent.touched.clone();
    // A plan can change an output's owner when an edit names only its sibling.
    for name in previous
        .groups
        .iter()
        .chain(&next.groups)
        .flat_map(|entry| &entry.members)
    {
        if changes_group(previous, next, name) {
            touched.insert(name.clone());
        }
    }
    touched
}

pub(in crate::manager_runtime) enum CommitTopology<'a> {
    Assignments(&'a BTreeMap<String, Assignment>),
    Planned(&'a Desired),
}

/// How a running member takes its next assignment (decision `groups/live-applied-settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Fit {
    /// Nothing changes.
    Same,
    /// The running process takes the change: power policies, user properties
    /// (checked separately), `fps` not above the launched one under `cap`.
    Live,
    /// A new generation is needed.
    Relaunch,
}

/// Compares the assignment a member was `launched` with, the one in effect
/// (`current`) and the `next` one.
pub(super) fn fit(launched: &Assignment, current: &Assignment, next: &Assignment) -> Fit {
    if current == next {
        return Fit::Same;
    }
    let strip = |assignment: &Assignment| {
        let mut assignment = assignment.clone();
        assignment.power = crate::config::power::OutputPower::default();
        assignment.properties.clear();
        assignment
    };
    let mut launched_live = strip(launched);
    let next_live = strip(next);
    // Under `cap` a lower fps is the same as a presentation cap; a higher
    // one or another mode changes the launched schedule.
    if launched.fps_mode == wlr_platform::FpsMode::Cap
        && next.fps_mode == wlr_platform::FpsMode::Cap
        && next.fps <= launched.fps
    {
        launched_live.fps = next.fps;
    }
    if launched_live == next_live {
        Fit::Live
    } else {
        Fit::Relaunch
    }
}

/// The property values that change from `current` to `next`, each with the
/// value the running wallpaper must take (a removed user value becomes the
/// preset or default value). `None` when one of them needs a new preparation.
pub(crate) fn live_property_changes(
    current: &Assignment,
    next: &Assignment,
) -> Result<Option<Vec<(String, wlr_content::PropertyValue)>>> {
    let mut names: BTreeSet<&String> = next
        .properties
        .iter()
        .filter(|(name, value)| current.properties.get(*name) != Some(value))
        .map(|(name, _)| name)
        .collect();
    names.extend(
        current
            .properties
            .keys()
            .filter(|name| !next.properties.contains_key(*name)),
    );
    if names.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let resolved = crate::project_selection::resolve_assignment(next)
        .context("resolving the next group assignment")?;
    let bindings = match resolved.project().kind() {
        wlr_content::ProjectKind::Scene => Some(
            wlr_content::ScenePropertyBindings::load(&resolved, next.assets.as_deref())
                .context("reading scene property bindings")?,
        ),
        _ => None,
    };
    let mut changes = Vec::with_capacity(names.len());
    for name in names {
        if bindings.as_ref().is_some_and(|bindings| {
            matches!(
                bindings.route(name),
                wlr_content::ScenePropertyRoute::Reprepare
            )
        }) {
            return Ok(None);
        }
        let value = match next.properties.get(name) {
            Some(value) => value.clone(),
            None => {
                let Some(value) = resolved
                    .properties()
                    .schema(name)
                    .zip(
                        resolved
                            .properties()
                            .definitions()
                            .get(name)
                            .and_then(|definition| definition.value()),
                    )
                    .and_then(|(schema, value)| schema.typed_value(value))
                else {
                    return Ok(None);
                };
                value
            }
        };
        changes.push((name.clone(), value));
    }
    Ok(Some(changes))
}

impl GroupWorker {
    fn holds_output(&self, name: &str) -> bool {
        self.members
            .iter()
            .any(|member| member.expected.address.output == name && !member_detached(member))
    }

    fn blocks_group_successor(&self, id: &str, members: &[Assignment]) -> bool {
        group_retiring(self)
            && (self.process_id() == id
                || members
                    .iter()
                    .any(|member| self.holds_output(&member.output)))
    }

    /// Bounds the successor's wait by the root's whole retirement path: a
    /// root retiring by itself is stopped only after its members' detach
    /// deadlines, then gets the stop grace, one SIGKILL retry and the reap.
    fn bound_group_successor_wait(&mut self, now: Instant) {
        self.successor_deadline.get_or_insert_with(|| {
            let kill_at = match self.worker.stop {
                WorkerStop::Requested { kill_at } => kill_at.min(now + WORKER_STOP_GRACE),
                WorkerStop::Escalated => now,
                // The stop arms no kill deadline for a root that had already
                // exited: its scope's retirement still gets the stop grace.
                // A group root never parks.
                WorkerStop::NotRequested | WorkerStop::Parking { .. } | WorkerStop::Parked(_)
                    if self.stopping =>
                {
                    now + WORKER_STOP_GRACE
                }
                WorkerStop::NotRequested | WorkerStop::Parking { .. } | WorkerStop::Parked(_) => {
                    let stop_at = self
                        .members
                        .iter()
                        .filter(|member| member.stage == MemberStage::Detaching)
                        .filter_map(|member| member.deadline)
                        .fold(now, Instant::max);
                    stop_at + WORKER_STOP_GRACE
                }
            };
            // A detach deadline lies at most MEMBER_DETACH_GRACE ahead, so
            // the cap only states the bound the constant documents.
            (kill_at + WORKER_KILL_RETRY_DELAY + ESCALATION_REAP).min(now + GROUP_SUCCESSOR_WAIT)
        });
    }

    /// A live property change reaches every output still served by the root,
    /// including a member waiting for another process to take over.
    pub(in crate::manager_runtime) fn takes_live_recipe(
        &self,
        server: &Server,
        class: &[&Assignment],
    ) -> bool {
        self.worker.stage == Stage::Active
            && self.error.is_none()
            && self
                .members
                .iter()
                .filter(|member| !member.stop_requested)
                .all(|member| {
                    let launched = &member.expected.assignment;
                    let current = self.effective_assignment(member);
                    class
                        .iter()
                        .find(|next| next.output == member.expected.address.output)
                        .is_some_and(|next| {
                            server.generation_serves(&self.worker, next)
                                && fit(launched, current, next) != Fit::Relaunch
                                && live_property_changes(current, next)
                                    .is_ok_and(|changes| changes.is_some())
                        })
                })
    }
}

/// The generation is going away: stopping, crashed, or every member asked to
/// detach (the root then retires by itself).
pub(in crate::manager_runtime) fn group_retiring(group: &GroupWorker) -> bool {
    group.stopping || group.crashed || group.members.iter().all(|member| member.stop_requested)
}

/// Generation `group` already runs `specification`: the same members, each
/// with an assignment it takes without a new generation.
fn generation_runs(
    server: &Server,
    group: &GroupWorker,
    specification: &GroupSpecification,
) -> bool {
    let running: Vec<&GroupMember> = group
        .members
        .iter()
        .filter(|member| !member.stop_requested)
        .collect();
    running.len() == specification.members.len()
        && specification
            .members
            .iter()
            .all(|target| member_serves(server, group, target))
}

/// A member of the running `group` shows `target`, or can without another
/// process.
fn member_serves(server: &Server, group: &GroupWorker, target: &Assignment) -> bool {
    server.generation_serves(&group.worker, target)
        && group.members.iter().any(|member| {
            !member.stop_requested
                && !matches!(member.stage, MemberStage::Detaching | MemberStage::Failed)
                && !member_detached(member)
                && member.expected.address.output == target.output
                && fit(
                    &member.expected.assignment,
                    group.effective_assignment(member),
                    target,
                ) != Fit::Relaunch
        })
}

fn generation_matches<'next>(
    server: &Server,
    group: &GroupWorker,
    mut wanted: impl Iterator<Item = &'next Assignment>,
) -> bool {
    let mut shown = group.shown_members().map(|(_, assignment)| assignment);
    wanted.all(|target| {
        shown.next() == Some(target) && server.generation_serves(&group.worker, target)
    }) && shown.next().is_none()
}

fn selected_candidate_outputs(candidate: &GroupWorker, touched: &BTreeSet<String>) -> Vec<String> {
    candidate
        .members
        .iter()
        .filter(|member| !member.stop_requested)
        .map(|member| &member.expected.address.output)
        .filter(|name| touched.contains(*name))
        .cloned()
        .collect()
}

/// Why a live candidate retires without a rejection.
const SUPERSEDED: &str = "superseded by a newer command";
const REPLACEMENT_FAILED: &str = "the process with the changed files or the sound did not show";
pub(super) const STOPPED: &str = "stopped";
/// A candidate that ran out of something leaves whatever it shows.
const NO_RESOURCES: Option<Claim> = Some(Claim::RetryForResources);
const KEPT_APART: &str = "its outputs stay apart";
const RESOURCE_FALLBACK: &str = "retried break-before-make after a resource failure";

/// Test seams for supplying CPU workers and observing candidate starts and retirements.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::{Cell, RefCell};
    #[cfg(target_os = "linux")]
    use std::path::PathBuf;

    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) struct TestGroupRoot {
        pub(in crate::manager_runtime) worker: super::Worker,
        pub(in crate::manager_runtime::group_runtime) scopes: PathBuf,
        pub(in crate::manager_runtime::group_runtime) hello_deadline: Option<std::time::Instant>,
    }

    /// Starts the process of a launch key of this simulated desktop.
    #[cfg(target_os = "linux")]
    struct Launcher {
        launch: Box<dyn FnMut(&str) -> super::Worker>,
        scopes: PathBuf,
    }

    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) const TEST_GROUP_TOKEN: &str = "synthetic";

    thread_local! {
        static STARTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static RETIRED: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
        static ASSUMED: Cell<bool> = const { Cell::new(false) };
        static OUTPUT_CANDIDATES: RefCell<Vec<super::Worker>> = const { RefCell::new(Vec::new()) };
        #[cfg(target_os = "linux")]
        static GROUP_ROOTS: RefCell<Vec<TestGroupRoot>> = const { RefCell::new(Vec::new()) };
        #[cfg(target_os = "linux")]
        static LAUNCHER: RefCell<Option<Launcher>> = const { RefCell::new(None) };
        static SEPARATE: RefCell<Option<Vec<(String, crate::manager::Ticket)>>> =
            const { RefCell::new(None) };
        #[cfg(target_os = "linux")]
        static FAIL_MEMBER_STOP: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// The next independent candidate started on this thread for the
    /// output of `worker` is `worker` (with the new ticket) instead of a
    /// launched process: the CPU fixture cannot launch one.
    pub(in crate::manager_runtime) fn hand_in_output_candidate(worker: super::Worker) {
        OUTPUT_CANDIDATES.with(|cell| cell.borrow_mut().push(worker));
    }

    pub(super) fn take_output_candidate(output: &str) -> Option<super::Worker> {
        let handed_in = OUTPUT_CANDIDATES.with(|cell| {
            let mut workers = cell.borrow_mut();
            let index = workers.iter().position(|worker| worker.output == output)?;
            Some(workers.remove(index))
        });
        #[cfg(target_os = "linux")]
        let handed_in = handed_in.or_else(|| Some(launch(output)?.worker));
        handed_in
    }

    /// Until the returned guard is dropped, every process the manager starts
    /// on this thread, independent or a Shared root, is what `launch` makes
    /// of its output or group key at that moment.
    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) fn launch_with(
        scopes: PathBuf,
        launch: impl FnMut(&str) -> super::Worker + 'static,
    ) -> Launching {
        let launch = Box::new(launch);
        LAUNCHER.with(|cell| *cell.borrow_mut() = Some(Launcher { launch, scopes }));
        Launching(())
    }

    #[cfg(target_os = "linux")]
    #[must_use = "the launches end with the guard"]
    pub(in crate::manager_runtime) struct Launching(());

    #[cfg(target_os = "linux")]
    impl Drop for Launching {
        fn drop(&mut self) {
            LAUNCHER.with(|cell| cell.borrow_mut().take());
        }
    }

    #[cfg(target_os = "linux")]
    fn launch(key: &str) -> Option<TestGroupRoot> {
        LAUNCHER.with(|cell| {
            let mut launcher = cell.borrow_mut();
            let Launcher { launch, scopes } = launcher.as_mut()?;
            Some(TestGroupRoot {
                worker: launch(key),
                scopes: scopes.clone(),
                hello_deadline: None,
            })
        })
    }

    /// Supplies the next root of this Shared process and its stand-in scope parent.
    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) fn hand_in_group_root(worker: super::Worker, scopes: PathBuf) {
        hand_in_group_root_with_hello(worker, scopes, None);
    }

    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) fn hand_in_group_root_with_hello(
        worker: super::Worker,
        scopes: PathBuf,
        hello_deadline: Option<std::time::Instant>,
    ) {
        GROUP_ROOTS.with(|cell| {
            cell.borrow_mut().push(TestGroupRoot {
                worker,
                scopes,
                hello_deadline,
            });
        });
    }

    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) fn take_group_root(key: &str) -> Option<TestGroupRoot> {
        let handed_in = GROUP_ROOTS.with(|cell| {
            let mut roots = cell.borrow_mut();
            let index = roots.iter().position(|root| root.worker.output == key)?;
            Some(roots.remove(index))
        });
        handed_in.or_else(|| launch(key))
    }

    /// While on, an independent process opens its ticket but is not
    /// launched: the CPU fixture places the worker itself
    /// ([`separate_starts`]).
    #[cfg(target_os = "linux")]
    pub(crate) fn record_separate_starts() {
        SEPARATE.with(|cell| *cell.borrow_mut() = Some(Vec::new()));
    }

    /// Records a separate start instead of launching it; false when not
    /// recording.
    pub(in crate::manager_runtime) fn separate_started(
        name: &str,
        ticket: crate::manager::Ticket,
    ) -> bool {
        SEPARATE.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .map(|starts| starts.push((name.to_owned(), ticket)))
                .is_some()
        })
    }

    /// The start of `ticket` on `name` was recorded: it stands for a process.
    pub(super) fn separate_recorded(name: &str, ticket: crate::manager::Ticket) -> bool {
        SEPARATE.with(|cell| {
            cell.borrow().as_ref().is_some_and(|starts| {
                starts
                    .iter()
                    .any(|(output, started)| output == name && *started == ticket)
            })
        })
    }

    /// Separate starts recorded so far: output and ticket.
    #[cfg(target_os = "linux")]
    pub(crate) fn separate_starts() -> Vec<(String, crate::manager::Ticket)> {
        SEPARATE.with(|cell| cell.borrow().clone().unwrap_or_default())
    }

    /// While `assumed`, a candidate start on this thread is taken as
    /// successful without a launch: the CPU fixture cannot launch one, and
    /// places the candidate itself.
    #[cfg(target_os = "linux")]
    pub(crate) fn assume_candidate_starts(assumed: bool) {
        ASSUMED.with(|cell| cell.set(assumed));
    }

    pub(super) fn candidate_assumed() -> bool {
        ASSUMED.with(Cell::get)
    }

    pub(super) fn started(id: &str) {
        STARTED.with(|cell| cell.borrow_mut().push(id.to_owned()));
    }

    pub(super) fn retired(id: &str, reason: &str) {
        RETIRED.with(|cell| cell.borrow_mut().push((id.to_owned(), reason.to_owned())));
    }

    /// Groups whose candidate start was asked, in order.
    #[cfg(target_os = "linux")]
    pub(crate) fn starts() -> Vec<String> {
        STARTED.with(|cell| cell.borrow().clone())
    }

    /// Candidates retired without a rejection: group and reason.
    #[cfg(target_os = "linux")]
    pub(crate) fn retirements() -> Vec<(String, String)> {
        RETIRED.with(|cell| cell.borrow().clone())
    }

    thread_local! {
        static LAUNCH_ASSUMED: Cell<bool> = const { Cell::new(false) };
        static LAUNCHED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    /// While `assumed`, a fresh group launch on this thread whose outputs
    /// are free is recorded instead of spawning a root the CPU fixture
    /// cannot run.
    #[cfg(target_os = "linux")]
    pub(crate) fn assume_group_launches(assumed: bool) {
        LAUNCH_ASSUMED.with(|cell| cell.set(assumed));
    }

    pub(super) fn group_launch_assumed() -> bool {
        LAUNCH_ASSUMED.with(Cell::get)
    }

    thread_local! {
        static STANDS: RefCell<Vec<(String, super::GroupSpecification)>> =
            const { RefCell::new(Vec::new()) };
    }

    /// The assumed launch of `id` stands for a process that runs.
    fn stand_for(id: &str, specification: &super::GroupSpecification) {
        STANDS.with(|cell| {
            let mut stands = cell.borrow_mut();
            stands.retain(|(other, _)| other != id);
            stands.push((id.to_owned(), specification.clone()));
        });
    }

    pub(super) fn stands_for(id: &str, specification: &super::GroupSpecification) -> bool {
        STANDS.with(|cell| {
            let stands = cell.borrow();
            stands
                .iter()
                .any(|(other, stood)| other == id && stood == specification)
        })
    }

    pub(super) fn launched(id: &str, specification: &super::GroupSpecification) {
        stand_for(id, specification);
        LAUNCHED.with(|cell| cell.borrow_mut().push(id.to_owned()));
    }

    thread_local! {
        static LAUNCH_FAILS: Cell<bool> = const { Cell::new(false) };
    }

    /// While `fails`, a fresh group launch on this thread whose outputs are
    /// free fails as a spawn that cannot start (tests of a command failing
    /// after its Store write).
    #[cfg(target_os = "linux")]
    pub(crate) fn fail_group_launches(fails: bool) {
        LAUNCH_FAILS.with(|cell| cell.set(fails));
    }

    pub(super) fn group_launch_fails() -> bool {
        LAUNCH_FAILS.with(Cell::get)
    }

    /// Refuses one member stop while its siblings keep the shared transport.
    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) fn fail_next_member_stop(output: &str) {
        FAIL_MEMBER_STOP.with(|cell| *cell.borrow_mut() = Some(output.to_owned()));
    }

    #[cfg(target_os = "linux")]
    pub(super) fn member_stop_fails(output: &str) -> bool {
        FAIL_MEMBER_STOP.with(|cell| {
            cell.borrow_mut()
                .take_if(|target| target.as_str() == output)
                .is_some()
        })
    }

    /// Fresh group launches recorded while assumed, in order.
    #[cfg(target_os = "linux")]
    pub(crate) fn launches() -> Vec<String> {
        LAUNCHED.with(|cell| cell.borrow().clone())
    }
}

/// The member outputs of `specification`, in its order.
fn member_names(specification: &GroupSpecification) -> Vec<String> {
    specification
        .members
        .iter()
        .map(|member| member.output.clone())
        .collect()
}

fn changes_group(previous: &Desired, next: &Desired, output: &str) -> bool {
    previous.group_of(output).map(|group| &group.id) != next.group_of(output).map(|group| &group.id)
}

/// What happens to one running group.
enum GroupPlan<'next> {
    /// Keeps running: these members detach and the retained members take the updates.
    Keep {
        detach: Vec<usize>,
        live: Vec<(String, wlr_content::PropertyValue)>,
        updates: Vec<(Ticket, &'next Assignment)>,
    },
    /// The running generation retires and the desired group starts anew.
    Relaunch,
    /// The group is no longer wanted: every member detaches.
    Retire,
}

/// What a running group that goes on has to do.
struct LiveUpdates<'next> {
    detach: Vec<usize>,
    live: Vec<(String, wlr_content::PropertyValue)>,
    updates: Vec<(Ticket, &'next Assignment)>,
}

impl Server {
    /// The desired state in edit form.
    pub(crate) fn desired_edit(&self) -> Desired {
        Desired::from_parts(&self.desired, self.shared_desired.as_ref())
    }

    /// Replaces the desired assignments and groups in memory (persisted by
    /// the caller).
    pub(crate) fn set_desired(&mut self, next: &Desired) -> Result<()> {
        self.desired = next.assignments.clone();
        self.shared_desired = match next.to_runtime()? {
            RuntimeConfig::Shared(shared) => Some(shared),
            RuntimeConfig::Independent(_) => None,
        };
        self.planned_around = self.planned_around_now();
        Ok(())
    }

    /// Rebuilds the Shared document from `desired` and the planned groups,
    /// so a change of an independent assignment next to groups is kept with
    /// them. A member whose assignment is gone (`remove-assignment`) leaves
    /// its group; a group left with too few members is no longer planned
    /// (the next plan decides its outputs, decision `shared/auto-topology`).
    pub(crate) fn sync_shared_desired(&mut self) -> Result<()> {
        let Some(shared) = &self.shared_desired else {
            return Ok(());
        };
        let mut groups = Desired::from_parts(&BTreeMap::new(), Some(shared)).groups;
        for group in &mut groups {
            group
                .members
                .retain(|member| self.desired.contains_key(member));
        }
        groups
            .retain(|group| group.members.len() >= crate::config::shared::GroupLimits::MIN_MEMBERS);
        let next = Desired {
            assignments: self.desired.clone(),
            groups,
        };
        if next.assignments.len() == shared.assignments().len()
            && shared
                .assignments()
                .iter()
                .all(|assignment| next.assignments.get(&assignment.output) == Some(assignment))
        {
            return Ok(());
        }
        self.set_desired(&next)
            .context("desired assignments diverged from the Shared groups")
    }

    /// A running group (any generation, a candidate too) still holds
    /// `name`: a member that has not detached.
    pub(in crate::manager_runtime) fn output_held_by_group(&self, name: &str) -> bool {
        self.output_held_by_other_group(name, None)
    }

    /// A member of another generation still holds the output.
    pub(in crate::manager_runtime) fn output_held_by_other_group(
        &self,
        name: &str,
        showing_request: Option<u64>,
    ) -> bool {
        self.groups_holding_output(name)
            .any(|group| Some(group.worker.ticket.request) != showing_request)
    }

    pub(in crate::manager_runtime) fn groups_holding_output<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a GroupWorker> + 'a {
        self.groups
            .values()
            .chain(self.group_candidates.values())
            .filter(move |group| group.holds_output(name))
    }

    /// A departing member whose root still serves other members. A root
    /// retiring as a whole has its own process and scope teardown.
    fn member_retirement_on(&self, name: &str) -> Option<&GroupMember> {
        self.groups
            .values()
            .chain(self.group_candidates.values())
            .filter(|group| !group_retiring(group))
            .flat_map(|group| &group.members)
            .filter(|member| member.expected.address.output == name)
            .filter(|member| member.stage == MemberStage::Detaching)
            .max_by_key(|member| member_recovery_needed(member))
    }

    pub(in crate::manager_runtime) fn shared_member_retirement_timed_out(
        &self,
        name: &str,
    ) -> bool {
        self.member_retirement_on(name)
            .is_some_and(member_recovery_needed)
    }

    /// The member `address` kept its output past the detach deadline, and what
    /// waited for it gives up.
    pub(super) fn fail_shared_member_handoff(&mut self, address: &MemberAddress) -> Result<()> {
        let code = wlr_control::protocol::ProblemCode::CleanupUnconfirmed;
        self.state.cancel_ticket(&address.output, address.ticket);
        let request = address.group.request();
        self.record_member_failure(request, &address.output, code, MEMBER_DETACH_TIMEOUT)?;
        self.fail_recovery_blocked_commit(&address.output, MEMBER_DETACH_TIMEOUT);
        Ok(())
    }

    /// The running generation (not a candidate) whose member on `output`
    /// has not been asked to detach: group id and member index.
    pub(crate) fn live_member(&self, output: &str) -> Option<(String, usize)> {
        self.groups.iter().find_map(|(id, group)| {
            if group_retiring(group) || !live_independent_worker(&group.worker) {
                return None;
            }
            group
                .members
                .iter()
                .position(|member| {
                    member.expected.address.output == output
                        && !member.stop_requested
                        && !member_detached(member)
                        && member.stage != MemberStage::Failed
                })
                .map(|index| (id.clone(), index))
        })
    }

    /// Nothing but a Shared member holds `name`: an independent candidate
    /// may start next to it (transition 2 of decision `shared/auto-topology`).
    pub(crate) fn output_free_beside_member(&self, name: &str) -> bool {
        self.quiesce.is_none()
            && !self.output_held_independently(name)
            && !self.recovery.partial_output(name)
            && self
                .state
                .outputs
                .get(name)
                .is_none_or(|output| output.pending.is_none())
    }

    /// Independent owners (worker, quarantine, audio, held generation,
    /// pending transaction) of `name`.
    pub(crate) fn output_held_independently(&self, name: &str) -> bool {
        self.active.contains_key(name)
            || self.candidates.contains_key(name)
            || self.quarantine.iter().any(|worker| worker.output == name)
            || self.audio.contains_key(name)
            || self.recovery.has_output(name)
    }

    /// Everything a new generation of group `id` over `members` needs is free.
    pub(super) fn group_launch_ready(&self, id: &str, members: &[Assignment]) -> bool {
        let key = format!("@shared:{id}");
        self.quiesce.is_none()
            && !self.groups.contains_key(id)
            && !self.group_candidates.contains_key(id)
            && !self.audio.contains_key(&key)
            && !self.recovery.has_output(&key)
            && self.recovery.require_group_capability().is_ok()
            && members.iter().all(|member| {
                !self.output_held_by_group(&member.output)
                    && !self.output_held_independently(&member.output)
                    && self
                        .state
                        .outputs
                        .get(&member.output)
                        .is_none_or(|output| output.pending.is_none())
            })
    }

    /// Status overlay: the group is being rebuilt by the manager.
    pub(crate) fn group_transition(&self, id: &str) -> Option<wlr_control::protocol::Transition> {
        self.launches()
            .contains(&Launch::Group(id.to_owned()))
            .then_some(wlr_control::protocol::Transition::Reconfiguring)
    }

    /// Status overlay: the output waits for a launch the manager owes. An
    /// accepted change is answered before its launches are queued; until the
    /// loop runs it, its owed outputs are in transition as well.
    pub(crate) fn output_transition(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::Transition> {
        let pending = self.launch_owed_for(name)
            || self.waited_peer(name).is_some()
            || (self.accepted_work.is_some() && self.rejections.owes(name));
        pending.then_some(wlr_control::protocol::Transition::Reconfiguring)
    }

    /// Detaches member `index` of running group `id` with the ordinary member
    /// stop; the root retires itself once every member has detached.
    /// `Ok(false)`: its picture may not go.
    pub(in crate::manager_runtime) fn detach_member(
        &mut self,
        id: &str,
        index: usize,
        claim: Option<Claim>,
    ) -> Result<bool> {
        let group = self.groups.get(id).context("running group vanished")?;
        let address = &group.members[index].expected.address;
        let Some(leave) = self.member_may_leave(address, claim) else {
            return Ok(false);
        };
        let group = self.groups.get_mut(id).expect("just looked at");
        Self::detach_group_member(group, index, self.revision, leave).map(|()| true)
    }

    fn detach_group_member(
        group: &mut GroupWorker,
        index: usize,
        nonce: u64,
        leave: Leave,
    ) -> Result<()> {
        let member = &mut group.members[index];
        member.stop_requested = true;
        if group.crashed || group.worker.closed || group.worker.exit.is_some() {
            // A dead root has no control channel; scope extinction proves it.
            return Ok(());
        }
        #[cfg(all(test, target_os = "linux"))]
        if seam::member_stop_fails(&member.expected.address.output) {
            bail!(
                "controlled member stop failure on {}",
                member.expected.address.output
            );
        }
        group.stop_member(index, nonce, leave)
    }

    /// Detaches the `selected` members of group `id` in `slot` whose pictures may
    /// go.
    fn detach_members(
        &mut self,
        (slot, id): (GroupSlot, &str),
        nonce: u64,
        selected: impl Fn(&GroupMember) -> bool,
        claim: Option<Claim>,
        failures: &mut ExecutionFailures<'_>,
    ) {
        let group = match slot {
            GroupSlot::Running => self.groups.get(id),
            GroupSlot::Candidate => self.group_candidates.get(id),
        };
        let members = group.into_iter().flat_map(|group| &group.members);
        let leaving: Vec<(usize, Leave)> = members
            .enumerate()
            .filter(|(_, member)| selected(member))
            .filter_map(|(index, member)| {
                let leave = self.member_may_leave(&member.expected.address, claim)?;
                Some((index, leave))
            })
            .collect();
        let group = match slot {
            GroupSlot::Running => self.groups.get_mut(id),
            GroupSlot::Candidate => self.group_candidates.get_mut(id),
        };
        let Some(group) = group else {
            return;
        };
        for (index, leave) in leaving {
            let step = Self::detach_group_member(group, index, nonce, leave);
            failures.record([&group.members[index].expected.address.output], step);
        }
    }

    /// [`Self::start_group_candidate`]; in tests whose candidate the fixture
    /// places itself ([`seam::assume_candidate_starts`]), taken as started
    /// without a launch.
    fn candidate_started(&mut self, id: &str) -> Result<bool> {
        #[cfg(test)]
        if seam::candidate_assumed() {
            return Ok(true);
        }
        self.start_group_candidate(id)
    }

    /// Retires every member of running group `id` whose picture may go.
    fn retire_group(&mut self, id: &str, claim: Option<Claim>) -> Result<()> {
        let mut result = Ok(());
        self.detach_members(
            (GroupSlot::Running, id),
            self.revision,
            |_| true,
            claim,
            &mut ExecutionFailures::Command(&mut result),
        );
        result
    }

    /// Stops the selected candidate members by ticket. A candidate can retire
    /// as a whole before handoff if the command stops every member
    /// (decision `shared/output-owners`).
    pub(in crate::manager_runtime) fn stop_group_candidate_members(
        &mut self,
        id: &str,
        touched: &BTreeSet<String>,
        nonce: u64,
        failures: &mut OutputFailures,
    ) {
        let Some(candidate) = self
            .group_candidates
            .get(id)
            .filter(|group| !group_retiring(group))
        else {
            return;
        };
        let selected = |member: &GroupMember| {
            !member.stop_requested && touched.contains(&member.expected.address.output)
        };
        if !candidate.candidate_took_over() && candidate.members.iter().all(selected) {
            // Retirement can change the candidate's member state.
            let outputs = selected_candidate_outputs(candidate, touched);
            let stopped = self
                .retire_group_candidate(id, None, STOPPED)
                .and_then(|retired| {
                    if retired {
                        self.candidate_stop_result(id)?;
                    }
                    Ok(())
                });
            if let Err(error) = stopped {
                failures.record(&outputs, &error);
            }
            return;
        }
        self.detach_candidate_members(
            id,
            touched,
            nonce,
            &mut ExecutionFailures::Outputs(failures),
        );
    }

    fn reconcile_candidate_removal(
        &mut self,
        id: &str,
        touched: &BTreeSet<String>,
        failures: &mut ExecutionFailures<'_>,
    ) {
        let Some(candidate) = self
            .group_candidates
            .get(id)
            .filter(|candidate| !group_retiring(candidate))
        else {
            return;
        };
        if candidate.candidate_took_over() {
            self.detach_candidate_members(id, touched, self.revision, failures);
            return;
        }
        let selected = selected_candidate_outputs(candidate, touched);
        let stopped = self.supersede_group_candidate(id).and_then(|retired| {
            if retired {
                self.candidate_stop_result(id)?;
            }
            Ok(())
        });
        failures.record(&selected, stopped);
    }

    fn detach_candidate_members(
        &mut self,
        id: &str,
        touched: &BTreeSet<String>,
        nonce: u64,
        failures: &mut ExecutionFailures<'_>,
    ) {
        let Some(candidate) = self.group_candidates.get(id) else {
            return;
        };
        let selected = |member: &GroupMember| {
            !member.stop_requested && touched.contains(&member.expected.address.output)
        };
        for member in candidate.members.iter().filter(|member| selected(member)) {
            let address = &member.expected.address;
            self.state.cancel_ticket(&address.output, address.ticket);
        }
        let candidate = (GroupSlot::Candidate, id);
        self.detach_members(candidate, nonce, selected, None, failures);
    }

    /// Retires the independent owners of `name` without changing whether it
    /// is enabled: a group takes the output over once they are gone.
    pub(in crate::manager_runtime) fn retire_independent(
        &mut self,
        name: &str,
        claim: Option<Claim>,
    ) -> Result<()> {
        if !self.active.contains_key(name)
            && !self.candidates.contains_key(name)
            && !self.audio.contains_key(name)
        {
            return Ok(());
        }
        let Some(leave) = self.separate_may_leave(name, claim) else {
            return Ok(());
        };
        self.state.cancel(name);
        self.hand_over_or_stop_output_sound(name);
        if let Some(worker) = self.candidates.get(name) {
            self.state.cancel_candidate(name, worker.ticket);
        }
        let mut result = Ok(());
        for worker in self
            .candidates
            .get_mut(name)
            .into_iter()
            .chain(self.active.get_mut(name))
        {
            result = crate::web::finish(result, stop_worker(worker, leave));
        }
        result
    }

    /// The recipe each running Shared process shows now, by internal group
    /// id, from a member's effective assignment.
    /// A retiring generation shows nothing to keep.
    pub(crate) fn running_recipes(&self) -> BTreeMap<String, Assignment> {
        self.groups
            .iter()
            .filter(|(_, group)| !group_retiring(group))
            .filter_map(|(id, group)| {
                group
                    .shown_members()
                    .next()
                    .map(|(_, assignment)| (id.clone(), assignment.clone()))
            })
            .collect()
    }

    /// Output `name` shows a process other than Shared process `id`: an
    /// active independent worker, or an active member of another running
    /// group (transition 1 of decision `shared/auto-topology`: what a merge
    /// keeps showing until the new process presents).
    pub(crate) fn shown_outside(&self, id: &str, name: &str) -> bool {
        match self.owners(name).showing {
            Some(Owner::Independent {
                slot: IndependentSlot::Active,
                ..
            }) => self
                .active
                .get(name)
                .is_some_and(|worker| worker.stage == Stage::Active),
            Some(Owner::Independent {
                slot: IndependentSlot::Candidate,
                ..
            }) => true,
            Some(Owner::Member { id: other, .. }) => other != id,
            _ => self.candidate_holds_the_only_picture(name),
        }
    }

    /// Output `name` is still held by a process other than Shared process
    /// `id` (an independent owner, or a member of another generation that
    /// has not detached): the merge into `id` waits for it.
    pub(crate) fn held_outside(&self, id: &str, name: &str) -> bool {
        self.output_held_independently(name)
            || self
                .groups_holding_output(name)
                .any(|group| group.process_id() != id)
    }

    /// Takes `outputs` off every process other than Shared process `id`
    /// (transition 1): an independent owner retires, a member of another
    /// running group detaches (that group shrinks; its root retires after
    /// its last member).
    pub(in crate::manager_runtime) fn release_displaced(
        &mut self,
        id: &str,
        outputs: &[String],
        claim: Option<Claim>,
    ) -> Result<()> {
        let mut result = Ok(());
        for name in outputs {
            if !self.held_outside(id, name) {
                continue;
            }
            result = crate::web::finish(result, self.retire_independent(name, claim));
            // A candidate of another group preparing on the output gives way
            // when the plan no longer wants it there.
            let candidates: Vec<String> = self
                .group_candidates
                .keys()
                .filter(|other| other.as_str() != id)
                .cloned()
                .collect();
            for other in candidates {
                result =
                    crate::web::finish(result, self.supersede_group_candidate(&other).map(drop));
            }
            // The running member of another group detaches (K2b's member
            // release, `manager_topology_detach.rs`).
            if let Some((other, _)) = self.live_member(name).filter(|(other, _)| other != id) {
                result = crate::web::finish(
                    result,
                    self.release_group_member(&other, name, claim).map(drop),
                );
            }
        }
        result
    }

    /// How `outputs` join Shared process `id` (transition 1 of decision
    /// `shared/auto-topology`), a new one or a running one: make-before-break
    /// while something shows on one of them and two generations fit
    /// (`shared/group-candidate-fit`). Without room, a process that is only to
    /// share what shows already is not worth a dark output.
    pub(crate) fn merge_switch(&self, id: &str, outputs: &[String]) -> GroupSwitch {
        if !self.shows_inside(id) && !outputs.iter().any(|name| self.shown_outside(id, name)) {
            return GroupSwitch::BreakBeforeMake;
        }
        let CandidateFit::Exceeds { reason } = self.candidate_fits(id) else {
            return GroupSwitch::MakeBeforeBreak;
        };
        let shows = |name: &String| self.output_shows_its_wallpaper(name);
        let (switch, what) = if outputs.iter().any(shows) {
            (GroupSwitch::Apart, "its outputs stay apart")
        } else {
            (GroupSwitch::BreakBeforeMake, "break-before-make")
        };
        eprintln!(
            "manager shared group {id}: the next generation does not fit next to what shows ({reason}); {what}"
        );
        switch
    }

    /// Running group `id` has the picture of one of its outputs.
    fn shows_inside(&self, id: &str) -> bool {
        self.groups.get(id).is_some_and(|group| {
            !group_retiring(group)
                && group.error.is_none()
                && group.shown_members().any(|(name, _)| {
                    matches!(self.owners(name).showing,
                        Some(Owner::Member { id: owner, slot: GroupSlot::Running, .. })
                            if owner == id)
                })
        })
    }

    /// No process is shared by `names` until their next try: those that show
    /// their wallpaper go on with it, the others start separately.
    fn keep_apart(&mut self, id: &str, names: &[String]) {
        let shows = |name: &&String| self.output_shows_its_wallpaper(name);
        let mut apart: Vec<String> = names.iter().filter(|name| !shows(name)).cloned().collect();
        if apart.is_empty() {
            let outside = |name: &&String| self.shown_outside(id, name);
            apart = names.iter().filter(outside).cloned().collect();
        }
        for name in &apart {
            if let Some(attempts) = self.attempts_of(name) {
                attempts.part(attempts.number());
            }
        }
        self.replan();
    }

    /// Output `name` of running group `id` has a planned process outside
    /// `id` in `next` (another Shared process, or one of its own): the
    /// topology actions move it ([`Self::apply_topology`]), not the
    /// reconcile of `id`.
    fn planned_elsewhere(next: &Desired, enabled: &BTreeSet<String>, id: &str, name: &str) -> bool {
        match next.group_of(name) {
            Some(group) => group.id != id,
            None => enabled.contains(name) && next.assignments.contains_key(name),
        }
    }

    /// Detaches the members of running group `id` that have no planned
    /// process any more (disabled, removed); the ones planned elsewhere move
    /// by the topology actions.
    fn retire_unplanned_members(
        &mut self,
        id: &str,
        next: &Desired,
        failures: &mut ExecutionFailures<'_>,
    ) {
        let names: Vec<String> = self.groups.get(id).map_or_else(Vec::new, |group| {
            group
                .members
                .iter()
                .map(|member| member.expected.address.output.clone())
                .collect()
        });
        for name in names {
            let stays = next
                .group(id)
                .is_some_and(|entry| entry.members.contains(&name) && self.enabled.contains(&name));
            if stays || Self::planned_elsewhere(next, &self.enabled, id, &name) {
                continue;
            }
            failures.record(
                [&name],
                self.release_group_member(id, &name, None).map(drop),
            );
        }
    }

    /// The claim of a process that has to go before the next generation of group
    /// `id` starts; `None`: there is room, and what shows stays.
    fn no_room(&self, id: &str) -> Option<Claim> {
        NoRoom::by(&self.candidate_fits(id)).map(Claim::NoRoom)
    }

    /// How group `id` takes its next generation (decision
    /// `shared/group-make-before-break`).
    pub(crate) fn group_switch(&self, id: &str) -> GroupSwitch {
        self.merge_switch(id, &self.desired_outputs_of(id))
    }

    /// Retires the live candidate of group `id`, if any, without a
    /// rejection. Returns whether retirement started. The armed fallback
    /// is kept because it names what is shown.
    pub(in crate::manager_runtime) fn retire_group_candidate(
        &mut self,
        id: &str,
        claim: Option<Claim>,
        reason: &str,
    ) -> Result<bool> {
        let Some(candidate) = self
            .group_candidates
            .get(id)
            .filter(|group| !group_retiring(group))
        else {
            return Ok(false);
        };
        candidate.ensure_candidate_abortable(reason)?;
        let Some(leave) = self.group_candidate_may_leave(candidate, claim) else {
            return Ok(false);
        };
        #[cfg(test)]
        seam::retired(id, reason);
        let subject = crate::manager_runtime::rejection::Subject::Group(id.to_owned());
        self.holding_fallback(&subject, |server| {
            server.abort_group_candidate(id, leave, reason)
        })?;
        Ok(true)
    }

    /// The abort path keeps a failed stop dispatch on the retiring owner
    /// for cleanup. A removal command also reports it for the selected outputs.
    fn candidate_stop_result(&self, id: &str) -> Result<()> {
        if let Some(reason) = self
            .group_candidates
            .get(id)
            .and_then(|group| group.worker.stop_error.as_deref())
        {
            bail!("stopping candidate of Shared process {id}: {reason}");
        }
        Ok(())
    }

    /// The candidate of group `id` failed before `RetiringOld` with a
    /// resource error (out of memory, device lost; chunks 2 and 3b detect
    /// it): the same assignment is tried once more break-before-make (decision
    /// `manager/rollback-before-first-frame`). The candidate retires without a rejection, the running
    /// generation retires with the member stop and the owed launch starts the
    /// assignment once it is gone; if that fails before its first frame too,
    /// the armed fallback rolls back.
    pub(crate) fn group_candidate_resource_failure(&mut self, id: &str) -> Result<()> {
        let names = self.desired_outputs_of(id);
        if names.iter().all(|name| self.replaces_its_own_picture(name)) {
            // The new process was only to read changed files or to bring the
            // sound back: the picture is not taken off for that.
            let result = self
                .retire_group_candidate(id, NO_RESOURCES, REPLACEMENT_FAILED)
                .map(drop);
            self.keep_what_shows(&names);
            let failed = wlr_control::protocol::RejectedCode::ActivationFailed;
            self.fail_outputs(&names, failed, REPLACEMENT_FAILED);
            return result;
        }
        if names
            .iter()
            .any(|name| self.output_shows_its_wallpaper(name))
        {
            // Only the processes would change there: what shows is not taken off
            // for that.
            let result = self
                .retire_group_candidate(id, NO_RESOURCES, KEPT_APART)
                .map(drop);
            self.keep_apart(id, &names);
            return result;
        }
        if names
            .iter()
            .any(|name| self.shows_the_wanted_assignment(name))
        {
            // The wallpaper is the same, with another sound: one more failure
            // of its process, and the picture stays.
            let result = self
                .retire_group_candidate(id, NO_RESOURCES, REPLACEMENT_FAILED)
                .map(drop);
            for name in &names {
                if let Some(number) = self.attempts_of(name).map(|attempts| attempts.number()) {
                    self.process_failed(name, number, ProcessEnd::Failed, Instant::now());
                }
            }
            return result;
        }
        self.break_before_make_after_candidate(id, RESOURCE_FALLBACK)
    }

    /// The candidate of group `id` refused its prepared content as unfit for
    /// a Shared process before `RetiringOld` (decision `shared/auto-topology`,
    /// transition 7): it retires without a rejection, the running generation
    /// retires with the member stop, and the `members` start as separate
    /// processes once their outputs are free.
    pub(crate) fn group_candidate_refused_content(
        &mut self,
        id: &str,
        members: &[String],
        recipe: &Assignment,
        reason: &str,
    ) -> Result<()> {
        let mut result = self
            .retire_group_candidate(id, Some(Claim::ContentRefused), reason)
            .map(drop);
        if self
            .groups
            .get(id)
            .is_some_and(|group| !group_retiring(group))
        {
            // Make-before-break when the running generation shows and two
            // generations fit (rule 1): it keeps showing, each member
            // detaches at the first frame of its output's separate process
            // (`launch_output`). Otherwise it retires first.
            if self.group_switch(id) == GroupSwitch::BreakBeforeMake {
                let retired = self.retire_group(id, self.no_room(id));
                result = crate::web::finish(result, retired);
            }
        }
        crate::web::finish(
            result,
            self.separate_refused_group(id, members, recipe, reason),
        )
    }

    /// Nothing is left to show the candidate of group `id` on before
    /// `RetiringOld`: every member output went away (decision
    /// `shared/group-candidate-output-lost`), or the display itself (decision
    /// `manager/compositor-loss-is-a-restart`). No waiting for the prepare
    /// deadline and no rejection. The candidate only retires, and the owed
    /// launch waits until an output or the display is back. A member that lost
    /// its output while others keep theirs only waits for it (decision
    /// `shared/group-candidate-absent-output`).
    pub(crate) fn group_candidate_waits(&mut self, id: &str, reason: &str) -> Result<()> {
        self.retire_group_candidate(id, Some(Claim::OutputHeld), reason)
            .map(drop)
    }

    /// The candidate of group `id` retires without a rejection and the same
    /// assignment starts break-before-make: the running generation retires
    /// with the member stop, the owed launch starts it once it is gone.
    fn break_before_make_after_candidate(&mut self, id: &str, reason: &str) -> Result<()> {
        let mut result = self
            .retire_group_candidate(id, NO_RESOURCES, reason)
            .map(drop);
        if self
            .groups
            .get(id)
            .is_some_and(|group| !group_retiring(group))
        {
            let retired = self.retire_group(id, Some(Claim::RetryForResources));
            result = crate::web::finish(result, retired);
        }
        // A merge candidate's outputs leave the processes they joined from
        // too (transition 1 of decision `shared/auto-topology`).
        match self.enabled_specification(id) {
            Ok(Some(specification)) => {
                let names = member_names(&specification);
                let retry = Some(Claim::RetryForResources);
                result = crate::web::finish(result, self.release_displaced(id, &names, retry));
            }
            Ok(None) => {}
            Err(error) => result = crate::web::finish(result, Err(error)),
        }
        result
    }

    /// The desired specification of group `id` over its enabled members;
    /// `None` when the group is not desired or no member is enabled.
    fn enabled_specification(&self, id: &str) -> Result<Option<GroupSpecification>> {
        let Some(specification) = self.shared_desired.as_ref().and_then(|shared| {
            shared
                .specifications()
                .into_iter()
                .find(|specification| specification.id == id)
        }) else {
            return Ok(None);
        };
        let enabled: BTreeSet<String> = specification
            .members
            .iter()
            .map(|member| member.output.clone())
            .filter(|name| self.enabled.contains(name))
            .collect();
        if enabled.is_empty() {
            return Ok(None);
        }
        if enabled.len() < specification.members.len() {
            project_enabled_specification(specification, &enabled).map(Some)
        } else {
            Ok(Some(specification))
        }
    }

    /// The candidate that still prepares or is completing its takeover.
    fn live_group_candidate(&self, id: &str) -> Option<&GroupWorker> {
        self.group_candidates
            .get(id)
            .filter(|group| !group_retiring(group))
    }

    /// Whether the desired Shared launch belongs to a different generation.
    pub(super) fn group_replacement_pending(&self, group: &GroupWorker, output: &str) -> bool {
        let Some(id) = self.desired_group_of(output) else {
            return false;
        };
        if self
            .live_group_candidate(&id)
            .is_some_and(|candidate| candidate.worker.ticket != group.worker.ticket)
        {
            return true;
        }
        if !self.launch_owed_for(output) {
            return false;
        }
        // A promoted candidate can commit before launch_owed clears its launch.
        // Compare the entire generation so an unchanged sibling's frame cannot
        // satisfy a launch owed for another member's change.
        group.process_id() != id
            || group.error.is_some()
            || !self.enabled_specification(&id).is_ok_and(|specification| {
                specification.is_some_and(|specification| {
                    generation_matches(self, group, specification.members.iter())
                })
            })
    }

    /// `candidate` runs the enabled members of the desired group, and what differs
    /// it takes live once it shows ([`Self::follow_live_edits`]).
    fn candidate_serves(&self, candidate: &GroupWorker, wanted: &[Assignment]) -> bool {
        let members = || {
            candidate
                .members
                .iter()
                .filter(|member| !member.stop_requested)
        };
        members().count() == wanted.len()
            && members().zip(wanted).all(|(member, target)| {
                let launched = &member.expected.assignment;
                let current = candidate.effective_assignment(member);
                target.output == launched.output
                    && self.generation_serves(&candidate.worker, target)
                    && match fit(launched, current, target) {
                        Fit::Same => true,
                        Fit::Live => matches!(live_property_changes(current, target), Ok(Some(_))),
                        Fit::Relaunch => false,
                    }
            })
    }

    /// Retires the live candidate of group `id` if the desired state no
    /// longer wants what it prepares. Returns whether it did. Where its frame is
    /// the only picture of an output, that member goes on without the others.
    pub(crate) fn supersede_group_candidate(&mut self, id: &str) -> Result<bool> {
        let Some(candidate) = self.live_group_candidate(id) else {
            return Ok(false);
        };
        if candidate.candidate_took_over() {
            return Ok(false);
        }
        let wanted = self
            .enabled_specification(id)?
            .is_some_and(|specification| self.candidate_serves(candidate, &specification.members));
        if wanted {
            return Ok(false);
        }
        let wanted = |name: &String| self.enabled.contains(name) && self.desired.contains_key(name);
        let members = candidate.members.iter();
        let (stay, leave): (Vec<_>, Vec<_>) = members
            .filter(|member| !member.stop_requested)
            .partition(|member| {
                self.holds_the_only_picture(member) && wanted(&member.expected.address.output)
            });
        let leave: BTreeSet<String> = leave
            .into_iter()
            .map(|member| member.expected.address.output.clone())
            .collect();
        if stay.is_empty() {
            return self.retire_group_candidate(id, None, SUPERSEDED);
        }
        let mut result = Ok(());
        let revision = self.revision;
        let failures = &mut ExecutionFailures::Command(&mut result);
        self.detach_candidate_members(id, &leave, revision, failures);
        result.map(|()| false)
    }

    /// Decides what happens to running group `id` for the next desired state.
    /// A superseded candidate or a failed live step can leave the last saved
    /// assignment ahead of what the running generation took.
    fn plan_group<'next>(
        &self,
        group: &GroupWorker,
        next: &'next Desired,
        enabled: &BTreeSet<String>,
    ) -> Result<GroupPlan<'next>> {
        let id = group.process_id();
        let Some(entry) = next.group(id) else {
            return Ok(GroupPlan::Retire);
        };
        let wanted: Vec<&String> = entry
            .members
            .iter()
            .filter(|member| enabled.contains(*member))
            .collect();
        if wanted.is_empty() {
            return Ok(GroupPlan::Retire);
        }
        if group_retiring(group) || group.error.is_some() || group.worker.to_rebuild() {
            return Ok(GroupPlan::Relaunch);
        }
        // Every wanted member must run in this generation already; the
        // member list of a running process cannot grow.
        let running = |name: &str| {
            group
                .members
                .iter()
                .any(|member| member.expected.address.output == name && !member.stop_requested)
        };
        if !wanted.iter().all(|name| running(name)) {
            return Ok(GroupPlan::Relaunch);
        }
        let mut live = None;
        let mut detach = Vec::new();
        let mut updates = Vec::new();
        for (index, member) in group.members.iter().enumerate() {
            let name = &member.expected.address.output;
            if member.stop_requested {
                continue;
            }
            if !wanted.contains(&name) {
                // An output planned in another process moves by the topology
                // actions: a merge takes it off after its first frames, a
                // detach launches its own process first.
                if !Self::planned_elsewhere(next, enabled, id, name) {
                    detach.push(index);
                }
                continue;
            }
            let current = group.effective_assignment(member);
            let Some(target) = next.assignments.get(name) else {
                return Ok(GroupPlan::Relaunch);
            };
            // The root's sound route and pointer policy are fixed at launch:
            // a Web group follows a changed pointer switch by
            // make-before-break, as an independent worker does (decision
            // `shared/web-groups`).
            if !self.generation_serves(&group.worker, target) {
                return Ok(GroupPlan::Relaunch);
            }
            match fit(&member.expected.assignment, current, target) {
                Fit::Same => {}
                Fit::Live => {
                    let Some(changes) = live_property_changes(current, target)? else {
                        return Ok(GroupPlan::Relaunch);
                    };
                    if !changes.is_empty() {
                        // The recipe is common to every member. Send once per root.
                        live.get_or_insert(changes);
                    }
                    updates.push((member.expected.address.ticket, target));
                }
                Fit::Relaunch => return Ok(GroupPlan::Relaunch),
            }
        }
        Ok(GroupPlan::Keep {
            detach,
            live: live.unwrap_or_default(),
            updates,
        })
    }

    /// The outputs that can bring a Shared process into a transition.
    fn transition_members<'state>(
        &'state self,
        id: &str,
        next: &'state Desired,
    ) -> impl Iterator<Item = &'state String> {
        self.groups
            .get(id)
            .into_iter()
            .chain(self.group_candidates.get(id))
            .flat_map(|group| &group.members)
            .map(|member| &member.expected.address.output)
            .chain(next.group(id).into_iter().flat_map(|entry| &entry.members))
    }

    /// The outputs that `assignments` gives another wallpaper.
    pub(in crate::manager_runtime) fn renewed_outputs(
        &self,
        assignments: &BTreeMap<String, Assignment>,
    ) -> BTreeSet<String> {
        assignments
            .iter()
            .filter(|(name, assignment)| self.desired.get(*name) != Some(*assignment))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Enabled outputs of a non-retiring Shared generation that the command
    /// replaces under the same id. Reconcile reports any planning errors.
    pub(in crate::manager_runtime) fn relaunch_outputs(
        &self,
        previous: &Desired,
        next: &Desired,
        enabled: &BTreeSet<String>,
        touched: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut outputs = BTreeSet::new();
        for entry in &next.groups {
            let id = &entry.id;
            if !self
                .transition_members(id, next)
                .any(|name| touched.contains(name) || changes_group(previous, next, name))
            {
                continue;
            }
            let wanted = || {
                entry
                    .members
                    .iter()
                    .filter(|name| enabled.contains(*name))
                    .filter_map(|name| next.assignments.get(name))
            };
            let candidate = self.live_group_candidate(id);
            let replaced = match candidate {
                Some(candidate) if !candidate.candidate_took_over() => {
                    !generation_matches(self, candidate, wanted())
                }
                // The handoff cannot be aborted. From here the candidate is
                // the generation that will take the running slots.
                _ => candidate
                    .or_else(|| self.groups.get(id))
                    .is_some_and(|group| {
                        !group_retiring(group)
                            && matches!(
                                self.plan_group(group, next, enabled),
                                Ok(GroupPlan::Relaunch)
                            )
                    }),
            };
            if replaced {
                outputs.extend(wanted().map(|assignment| assignment.output.clone()));
            }
        }
        outputs
    }

    /// Moves the running state to the accepted desired state (persisted by
    /// the caller); see the module documentation. Records revisions for
    /// successful live sends even if another step of the transition fails.
    pub(crate) fn reconcile(
        &mut self,
        previous: &Desired,
        intent: &Intent,
        revisions: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        let mut result = Ok(());
        self.reconcile_steps(
            previous,
            intent,
            revisions,
            &mut ExecutionFailures::Command(&mut result),
        );
        result
    }

    /// Reconciles the durable removal and records failures by output. An
    /// unplannable group does not prevent later groups from releasing outputs.
    pub(in crate::manager_runtime) fn reconcile_removal(
        &mut self,
        previous: &Desired,
        intent: &Intent,
    ) -> OutputFailures {
        let mut failures = OutputFailures::default();
        self.reconcile_steps(
            previous,
            intent,
            &mut BTreeMap::new(),
            &mut ExecutionFailures::Outputs(&mut failures),
        );
        failures
            .failures
            .retain(|name, _| intent.touched.contains(name));
        failures
    }

    /// Running group `id` goes on: the members that `updates` name leave, the
    /// others take the edits live. `true`: what the Store has as shown changed.
    fn keep_group(
        &mut self,
        id: &str,
        next: &Desired,
        updates: LiveUpdates<'_>,
        revisions: &mut BTreeMap<String, u64>,
        affected: &BTreeSet<String>,
        failures: &mut ExecutionFailures<'_>,
    ) -> bool {
        let mut confirmed_changed = false;
        let mut applied = true;
        for index in updates.detach {
            let step = self.detach_member(id, index, None).map(drop);
            applied &= step.is_ok();
            let output = &self.groups[id].members[index].expected.address.output;
            failures.record([output], step);
        }
        for (name, value) in super::properties::in_revision_order(updates.live, revisions) {
            let sent = self.send_group_property(id, &name, value, false, revisions);
            if sent.is_ok() {
                confirmed_changed |= self.record_group_property(id, next, &name);
            }
            applied &= sent.is_ok();
            failures.record(affected, sent);
        }
        if applied {
            let group = self
                .groups
                .get_mut(id)
                .expect("a kept group only detaches members and takes commands");
            for (ticket, target) in updates.updates {
                // A member that has yet to show persists this ticket at its first frame.
                self.state.update_pending_assignment(ticket, target);
                group
                    .terminal
                    .effective_assignments
                    .insert(target.output.clone(), target.clone());
            }
        }
        confirmed_changed
    }

    /// The Shared processes that show take the edits that came while they were
    /// taking over: a candidate has no commands, and the edit was accepted.
    fn follow_live_edits(&mut self) {
        let next = self.desired_edit();
        let lagging: Vec<String> = self
            .groups
            .iter()
            .filter(|(id, group)| {
                next.group(id).is_some()
                    && !group_retiring(group)
                    && group.worker.stage == Stage::Active
                    && group.shown_members().any(|(name, shown)| {
                        next.assignments
                            .get(name)
                            .is_some_and(|wanted| wanted != shown)
                    })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in lagging {
            let plan = self.plan_group(&self.groups[&id], &next, &self.enabled);
            let Ok(GroupPlan::Keep { live, updates, .. }) = plan else {
                continue;
            };
            let updates = LiveUpdates {
                detach: Vec::new(),
                live,
                updates,
            };
            let affected = updates.updates.iter();
            let affected = affected.map(|(_, target)| target.output.clone()).collect();
            let mut failures = OutputFailures::default();
            self.store_owed |= self.keep_group(
                &id,
                &next,
                updates,
                &mut BTreeMap::new(),
                &affected,
                &mut ExecutionFailures::Outputs(&mut failures),
            );
            for (name, error) in failures.failures {
                eprintln!("manager output {name}: taking an accepted edit: {error}");
            }
        }
    }

    fn reconcile_steps(
        &mut self,
        previous: &Desired,
        intent: &Intent,
        revisions: &mut BTreeMap<String, u64>,
        failures: &mut ExecutionFailures<'_>,
    ) {
        let next = self.desired_edit();
        let touched = reconciliation_outputs(previous, &next, intent);
        for name in &touched {
            self.retire_stale_output_candidate(name);
        }
        let mut confirmed_changed = false;
        // Running groups the command concerns.
        let running: BTreeSet<String> = self
            .groups
            .keys()
            .chain(self.group_candidates.keys())
            .cloned()
            .collect();
        for id in running {
            let members: BTreeSet<String> = self.transition_members(&id, &next).cloned().collect();
            if members.is_disjoint(&touched) {
                continue;
            }
            let affected = || members.intersection(&intent.touched);
            if matches!(failures, ExecutionFailures::Outputs(_)) {
                // Topology release only stops running members. A candidate
                // that took over must release the removed outputs by ticket.
                self.reconcile_candidate_removal(&id, &intent.touched, failures);
            }
            if next.group(&id).is_none() && previous.group(&id).is_none() {
                // The remaining pictures belong to this generation until
                // the next process takes over (decision `shared/output-owners`).
                failures.step(|step| self.release_separating(&id, &next, &touched, step));
                if !intent.start || next.group(&id).is_none() {
                    continue;
                }
            }
            // A live candidate the next desired state no longer wants
            // retires first; the running generation stays.
            if matches!(failures, ExecutionFailures::Command(_)) {
                failures.record(affected(), self.supersede_group_candidate(&id).map(drop));
            }
            let Some(group) = self.groups.get(&id) else {
                continue;
            };
            let plan = match self.plan_group(group, &next, &self.enabled) {
                Ok(plan) => plan,
                Err(error) => {
                    failures.record(affected(), Err(error));
                    continue;
                }
            };
            failures.step(|failures| match plan {
                GroupPlan::Keep {
                    detach,
                    live,
                    updates,
                } => {
                    let affected = affected().cloned().collect();
                    let updates = LiveUpdates {
                        detach,
                        live,
                        updates,
                    };
                    confirmed_changed |=
                        self.keep_group(&id, &next, updates, revisions, &affected, failures);
                }
                // A removal starts nothing: who stays keeps the picture.
                GroupPlan::Relaunch
                    if !intent.start
                        && next.group(&id).is_some()
                        && !group_retiring(&self.groups[&id]) =>
                {
                    self.retire_unplanned_members(&id, &next, failures);
                }
                // The new generation is owed, and `launch_group` chooses how it
                // takes the outputs.
                GroupPlan::Relaunch => {}
                GroupPlan::Retire => {
                    if !group_retiring(&self.groups[&id]) {
                        self.retire_unplanned_members(&id, &next, failures);
                    }
                }
            });
        }
        if intent.start {
            for name in &touched {
                // A surviving owner can still finish the change. Only end the
                // debt here when a launch is required.
                if self.enabled.contains(name)
                    && next.group_of(name).is_none()
                    && next.assignments.contains_key(name)
                    && self.output_requires_recovery(name)
                    && !self.owners(name).has_process()
                {
                    self.fail_recovery_blocked_launch(&Launch::Output(name.clone()));
                }
            }
        }
        if confirmed_changed {
            let saved = self.persist_live_group_confirmed();
            if let Err(error) = &saved
                && !self.uncertain
            {
                self.store_owed = true;
                self.last_error = Some(crate::manager::problem(
                    wlr_control::protocol::ProblemCode::InternalError,
                    &bounded(error),
                ));
            }
            failures.record(&intent.touched, saved);
        }
        if let Err(error) = self.launch_owed(true) {
            match failures {
                ExecutionFailures::Command(_) => failures.record(&intent.touched, Err(error)),
                ExecutionFailures::Outputs(_) => {
                    eprintln!(
                        "manager: launching owed workers at revision {} failed: {error:#}",
                        self.revision
                    );
                }
            }
        }
    }

    /// The launches that are owed now. Nothing keeps a list of them: a process
    /// of the plan is owed one while its outputs may start and nothing serves
    /// them. So none is forgotten, and none outlives its reason.
    pub(in crate::manager_runtime) fn launches(&self) -> BTreeSet<Launch> {
        let mut owed = BTreeSet::new();
        for name in &self.enabled {
            let Some(assignment) = self.desired.get(name) else {
                continue;
            };
            if !self.may_start(name) {
                continue;
            }
            match self.desired_group_of(name) {
                Some(id) => {
                    let launch = Launch::Group(id);
                    if !owed.contains(&launch)
                        && let Launch::Group(id) = &launch
                        && self.group_needs_process(id)
                    {
                        owed.insert(launch);
                    }
                }
                None if self.output_needs_process(name, assignment) => {
                    owed.insert(Launch::Output(name.clone()));
                }
                None => {}
            }
        }
        owed
    }

    /// Some process shows the wanted wallpaper on `name`, whichever it is
    /// planned for.
    pub(in crate::manager_runtime) fn output_shows_its_wallpaper(&self, name: &str) -> bool {
        self.desired.get(name).is_some_and(|assignment| {
            self.member_shows_frame(name, assignment)
                || self.active.get(name).is_some_and(|worker| {
                    live_independent_worker(worker)
                        && self.generation_serves(worker, assignment)
                        && self
                            .state
                            .outputs
                            .get(name)
                            .and_then(|output| output.confirmed.as_ref())
                            == Some(assignment)
                })
        })
    }

    /// A process of its own shows the wanted wallpaper on `name`, or was told to.
    pub(super) fn has_its_own_process(&self, name: &str) -> bool {
        let shows_alone = matches!(
            self.owners(name).showing,
            Some(Owner::Independent {
                slot: IndependentSlot::Active,
                ..
            })
        ) && self.output_shows_its_wallpaper(name);
        let coming = self.candidate_holds_the_only_picture(name)
            && self.candidates.get(name).is_some_and(|worker| {
                self.candidate_assignment(name, worker.ticket) == self.desired.get(name)
            });
        shows_alone || coming
    }

    /// [`member_serves`] for callers outside this module.
    pub(in crate::manager_runtime) fn member_serves(
        &self,
        group: &GroupWorker,
        target: &Assignment,
    ) -> bool {
        member_serves(self, group, target)
    }

    /// The running member on `name` has a frame of `assignment`, confirmed or
    /// about to be.
    fn member_shows_frame(&self, name: &str, assignment: &Assignment) -> bool {
        let Some(Owner::Member {
            id,
            slot: GroupSlot::Running,
            ..
        }) = self.owners(name).showing
        else {
            return false;
        };
        self.groups
            .get(id)
            .is_some_and(|group| member_serves(self, group, assignment))
            && !self.pointer_needs_separate(assignment)
            && !self.refused(assignment, &super::topology::ProjectFacts::default())
    }

    /// No process runs the generation that group `id` wants. A candidate next
    /// to the running one leaves the launch owed until it takes over.
    fn group_needs_process(&self, id: &str) -> bool {
        let Ok(Some(specification)) = self.enabled_specification(id) else {
            return false;
        };
        #[cfg(test)]
        if seam::stands_for(id, &specification) {
            return false;
        }
        // They start together: a pause of one holds all of them.
        specification
            .members
            .iter()
            .all(|member| self.may_start(&member.output))
            && !self.groups.get(id).is_some_and(|group| {
                !group_retiring(group)
                    && specification
                        .members
                        .iter()
                        .all(|member| member_serves(self, group, member))
            })
    }

    /// No process shows or prepares `assignment` on `name`, which has none
    /// planned to share.
    fn output_needs_process(&self, name: &str, assignment: &Assignment) -> bool {
        #[cfg(test)]
        if self.state.outputs.get(name).is_some_and(|output| {
            let slots = [output.pending.as_ref(), output.candidate.as_ref()];
            slots.into_iter().flatten().any(|slot| {
                &slot.assignment == assignment && seam::separate_recorded(name, slot.ticket)
            })
        }) {
            return false;
        }
        // One that ended by itself is judged before another starts.
        let prepares = self.candidates.get(name).is_some_and(|worker| {
            worker.stop == super::WorkerStop::NotRequested
                && !worker.superseded()
                && !worker.refused
                && self.independent_candidate_wanted(name, worker)
        });
        let member_prepares = || {
            matches!(self.owners(name).preparing, Some(Owner::Member { .. }))
                && !self.refused(assignment, &super::topology::ProjectFacts::default())
        };
        let shows = self.output_shows_its_wallpaper(name) && !self.loses_its_process(name);
        !prepares && !shows && !member_prepares()
    }

    /// The outputs the plan goes around now, and those it keeps apart.
    pub(in crate::manager_runtime) fn planned_around_now(&self) -> BTreeSet<String> {
        self.enabled
            .iter()
            .filter(|name| self.launch_blocked(name))
            .chain(self.alone())
            .cloned()
            .collect()
    }

    /// Ends what shows on outputs without a wallpaper: a refused change can take
    /// the only one away while a process of it goes on.
    fn end_unwanted(&mut self) {
        let unwanted: Vec<String> = self
            .active
            .iter()
            .chain(&self.candidates)
            .filter(|(name, worker)| {
                !self.desired.contains_key(*name)
                    && live_independent_worker(worker)
                    && !self.recovery.closed(worker.ticket)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in unwanted {
            if let Err(error) = self.retire_independent(&name, None) {
                eprintln!("manager output {name}: ending what nobody wants: {error:#}");
            }
        }
    }

    /// Starts every owed launch whose outputs, process, scope and audio are
    /// free; drops the ones no longer wanted. A launch that fails ends the
    /// owed change of each of its outputs `failed` (decision
    /// `protocol/transaction-terminal-event`); it is never the error of the
    /// command that owes it, which is answered `accepted` (decision
    /// `protocol/v2-without-groups`, review H N1). The failure is its
    /// outputs' (their status and event), never a manager-wide `last_error`
    /// that would refuse commands on healthy outputs: the same refusal has
    /// the same consequences whenever the launch runs. `command`: called by
    /// the command that owes it (for the log only).
    pub(crate) fn launch_owed(&mut self, command: bool) -> Result<()> {
        // Keep accepted intent for the next start while retiring this epoch
        // (decision `manager/sigterm-exit-reflects-cleanup`).
        if self.quiesce.is_some() || self.recovery.shutdown_started() {
            return Ok(());
        }
        // Whoever calls: nothing starts beside a process of the previous manager.
        if self.previous.is_some() || self.launches_wait_for_display() {
            return Ok(());
        }
        let around = self.planned_around_now();
        if around != self.planned_around {
            self.replan();
        }
        self.follow_live_edits();
        self.end_unwanted();
        for launch in self.launches() {
            let launched = match &launch {
                Launch::Group(id) => self.launch_group(id),
                Launch::Output(name) => self.launch_output(name),
            };
            let Err(failure) = launched else {
                continue;
            };
            // The owed change never started: it ends `failed` (decision
            // `protocol/transaction-terminal-event`).
            let subject = match &launch {
                Launch::Group(id) => crate::manager_runtime::rejection::Subject::Group(id.clone()),
                Launch::Output(name) => {
                    crate::manager_runtime::rejection::Subject::Output(name.clone())
                }
            };
            let reason = bounded(&failure);
            let code = if matches!(launch, Launch::Group(_))
                && let Some(handshake) = failure.downcast_ref::<WorkerHandshakeFailure>()
            {
                // This root was spawned but could not prepare. Refuse its
                // change as for a candidate that failed before its first
                // frame. Recovery still supervises the held generation.
                let code = if handshake.timed_out {
                    wlr_control::protocol::RejectedCode::ActivationTimeout
                } else {
                    wlr_control::protocol::RejectedCode::ActivationFailed
                };
                let outputs = self.subject_outputs(&subject);
                match self.reject_outputs(&outputs, code, &reason) {
                    Ok(true) => continue,
                    Ok(false) => code,
                    Err(error) => {
                        eprintln!("manager: saving Shared handshake refusal: {error:#}");
                        continue;
                    }
                }
            } else {
                super::super::rejection::launch_failure_code(&failure)
            };
            self.fail_transaction(&subject, code, &reason);
            let what = match &launch {
                Launch::Group(id) => format!("Shared group {id}"),
                Launch::Output(name) => format!("output {name}"),
            };
            let origin = if command { "command" } else { "owed" };
            eprintln!("manager: {origin} launch of {what} failed: {failure:#}");
            // Shown on each output of the process.
            let message = format!("launch of {what} failed: {}", bounded(&failure));
            for name in self.subject_outputs(&subject) {
                if let Err(error) = self.launch_failed(&name, &message) {
                    eprintln!("manager: recording the failed launch on {name}: {error:#}");
                }
            }
        }
        Ok(())
    }

    fn bound_group_successor_wait(&mut self, id: &str, members: &[Assignment]) -> bool {
        let now = Instant::now();
        let mut waiting = false;
        for group in self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
        {
            if group.blocks_group_successor(id, members) {
                group.bound_group_successor_wait(now);
                waiting = true;
            }
        }
        waiting
    }

    pub(in crate::manager_runtime) fn expire_group_successor_waits(
        &mut self,
        now: Instant,
    ) -> Result<()> {
        let expired = |group: &GroupWorker| {
            group
                .successor_deadline
                .is_some_and(|deadline| now >= deadline)
        };
        if !self
            .groups
            .values()
            .chain(self.group_candidates.values())
            .any(expired)
        {
            return Ok(());
        }
        let ids: Vec<_> = self
            .launches()
            .into_iter()
            .filter_map(|launch| match launch {
                Launch::Group(id) => Some(id),
                Launch::Output(_) => None,
            })
            .collect();
        let mut outcome = Ok(());
        for id in ids {
            if self.live_group_candidate(&id).is_some() {
                continue;
            }
            let Some(specification) = self.enabled_specification(&id)? else {
                continue;
            };
            let mut first_reason = None;
            let stopped: BTreeSet<String> = specification
                .members
                .iter()
                .map(|member| member.output.clone())
                .filter(|name| self.launch_stop(name).is_some())
                .collect();
            for group in self
                .groups
                .values_mut()
                .chain(self.group_candidates.values_mut())
                .filter(|group| expired(group))
                .filter(|group| group.blocks_group_successor(&id, &specification.members))
            {
                let reason = format!(
                    "Shared process {} did not confirm cleanup before the replacement deadline",
                    group.process_id()
                );
                // A member that already detached no longer holds its output:
                // the retiring root cannot decide that output's fate.
                for member in group
                    .members
                    .iter_mut()
                    .filter(|member| !member_detached(member))
                {
                    let address = &member.expected.address;
                    if self.state.outputs.contains_key(&address.output) {
                        let stopped = stopped.contains(&address.output);
                        self.state.cancel_ticket(&address.output, address.ticket);
                        if !stopped {
                            let recorded = self.state.failed(
                                &address.output,
                                ProblemCode::CleanupUnconfirmed,
                                &reason,
                            );
                            outcome = crate::web::finish(outcome, recorded);
                        }
                        let doubt = Doubt::new(ProblemCode::CleanupUnconfirmed, &reason);
                        Doubt::raise(&mut member.doubt, doubt);
                        let output = &member.expected.address.output;
                        member.doubt.as_mut().expect("just raised").need(output);
                    }
                }
                // A launch the user asks for later gets a wait of its own.
                group.successor_deadline = None;
                first_reason.get_or_insert(reason);
            }
            if let Some(reason) = first_reason {
                let launch = Launch::Group(id);
                self.fail_recovery_blocked_launch_with_reason(&launch, &reason);
                self.store_owed = true;
            }
        }
        outcome
    }

    /// Every output of `specification` was there and went away. The live watch
    /// tells of a return that no process is left to report.
    fn outputs_went_away(&self, specification: &GroupSpecification) -> bool {
        specification
            .members
            .iter()
            .all(|member| self.output_absent(&member.output))
    }

    /// How the next generation of group `id` replaces what its outputs show.
    /// `None`: the launch waits for a monitor. A candidate prepares on the
    /// connected member outputs; a member without its output waits for it
    /// there as in the running generation (decision
    /// `shared/group-candidate-absent-output`). Without any connected output
    /// there is no candidate (decision `shared/no-candidate-without-output`):
    /// when every output went away the launch waits for one to come back
    /// (decision `shared/group-candidate-output-lost`); a generation whose
    /// members never bound shows nothing to keep and is replaced
    /// break-before-make.
    fn switch_beside(&self, id: &str, specification: &GroupSpecification) -> Option<GroupSwitch> {
        let connected = specification
            .members
            .iter()
            .any(|member| self.group_output_present(id, &member.output));
        if connected {
            Some(self.merge_switch(id, &member_names(specification)))
        } else if self.outputs_went_away(specification) {
            None
        } else {
            Some(GroupSwitch::BreakBeforeMake)
        }
    }

    /// Counts one owed process start for `outputs`, or refuses it: the last
    /// line of defence against a rule that keeps owing the same launch
    /// (decision `shared/no-candidate-without-output`). Such a start follows no
    /// failure, so the restart limits never see it.
    pub(crate) fn admit_launch(&mut self, outputs: &[String]) -> Result<bool> {
        let now = Instant::now();
        let mut admitted = true;
        for name in outputs {
            let shows = self.owners(name).showing.is_some();
            let reason = format!(
                "launches stopped: output {name} was given {} processes in a row and none settled; apply a wallpaper or run `manager start` to try again",
                crate::restart_policy::MAX_OWED_LAUNCHES
            );
            let limit = crate::manager::problem(ProblemCode::LaunchFailed, &reason);
            let within = self.attempts_of(name).is_none_or(|attempts| {
                attempts.resume_with_neighbour();
                attempts.launch(now, shows, limit)
            });
            if !within {
                // Its neighbours have counts of their own: the plan goes around
                // the output that is stopped.
                eprintln!("manager: {reason}");
                self.launch_failed(name, &reason)?;
                let failed = wlr_control::protocol::RejectedCode::ActivationFailed;
                self.fail_outputs(std::slice::from_ref(name), failed, &reason);
                admitted = false;
            }
        }
        Ok(admitted)
    }

    /// `Ok(true)`: launched or no longer wanted; `Ok(false)`: still waiting.
    /// A make-before-break candidate keeps the launch owed until it becomes
    /// the group's generation (or is refused, and the rollback makes the
    /// running generation the wanted one again).
    fn launch_group(&mut self, id: &str) -> Result<bool> {
        // The processes that show nothing go first: a Shared launch's fit
        // counted their memory as available (`group_fit::assess`).
        self.recovery
            .close_spare_window("a Shared process launches");
        self.recovery
            .evict_parked(crate::manager_runtime::owned_scope::EvictReason::CandidateMemory);
        let Some(specification) = self.enabled_specification(id)? else {
            return Ok(true);
        };
        let waiting_for_superseded_candidate = specification
            .members
            .iter()
            .any(|member| self.superseded_candidate_holds_output(&member.output));
        let retiring_member = specification
            .members
            .iter()
            .filter_map(|member| self.member_retirement_on(&member.output))
            .max_by_key(|member| member_recovery_needed(member));
        if let Some(member) = retiring_member {
            // One the user has answered for is only waited for.
            if member_recovery_needed(member) {
                let address = member.expected.address.clone();
                self.fail_shared_member_handoff(&address)?;
                return Ok(false);
            }
            return Ok(false);
        }
        if self.live_group_candidate(id).is_some() {
            // This generation is already preparing or taking over.
            return Ok(false);
        }
        // One of another group that prepares on the same outputs goes first.
        let preparing: Vec<String> = self
            .group_candidates
            .iter()
            .filter(|(other, candidate)| {
                let members = specification.members.iter();
                other.as_str() != id
                    && !group_retiring(candidate)
                    && members
                        .into_iter()
                        .any(|member| candidate.has_output(&member.output))
            })
            .map(|(other, _)| other.clone())
            .collect();
        for other in &preparing {
            self.supersede_group_candidate(other)?;
        }
        if !preparing.is_empty() {
            return Ok(false);
        }
        if (self.group_candidates.contains_key(id)
            || self.groups.get(id).is_none_or(group_retiring))
            && self.bound_group_successor_wait(id, &specification.members)
        {
            return Ok(false);
        }
        // A failed handoff can leave a newer Shared launch queued. Only
        // recover or a newly accepted intent may clear its requirement.
        if specification
            .members
            .iter()
            .any(|member| self.output_requires_recovery(&member.output))
        {
            if waiting_for_superseded_candidate
                && !specification
                    .members
                    .iter()
                    .any(|member| self.superseded_candidate_doubted(&member.output))
            {
                // The retiring candidate still has a deadline or a scope
                // proof to deliver. Its cleanup will settle the queued launch.
                return Ok(false);
            }
            let launch = Launch::Group(id.to_owned());
            self.fail_recovery_blocked_launch(&launch);
            // Without the blocked members it can be owed again.
            return Ok(false);
        }
        let running = self.groups.get(id);
        if let Some(group) = running
            && generation_runs(self, group, &specification)
        {
            // A healthy generation runs it already (an automatic
            // restart won, or a refused candidate rolled back).
            return Ok(true);
        }
        // Let the current preparation and handoff finish before launching
        // the merge (decision `shared/output-owners`). The launch stays owed
        // while a process prepares the wanted assignment.
        if specification.members.iter().any(|member| {
            let owners = self.owners(&member.output);
            let preparing = match owners.preparing {
                Some(Owner::Member {
                    id: running_id,
                    slot: GroupSlot::Running,
                    index,
                    ..
                }) => {
                    // An unbound running member has no frame to wait for
                    // (decision `shared/group-candidate-absent-output`).
                    self.groups[running_id].members[index].stage != MemberStage::Waiting
                        || self.group_output_present(running_id, &member.output)
                }
                Some(Owner::Independent { .. } | Owner::Member { .. }) => true,
                _ => false,
            };
            owners.conflicting
                || preparing
                || matches!(
                    owners.showing,
                    Some(
                        Owner::Independent {
                            slot: IndependentSlot::Candidate,
                            ..
                        } | Owner::Member {
                            slot: GroupSlot::Candidate,
                            ..
                        }
                    )
                )
        }) {
            return Ok(false);
        }
        let names = member_names(&specification);
        // A superseded independent process can still hold resources while
        // either an independent process or a Shared member shows.
        let waiting_for_separate_retirement = waiting_for_superseded_candidate
            || names.iter().any(|name| {
                self.output_held_independently(name)
                    && matches!(self.owners(name).showing, Some(Owner::Member { .. }))
            });
        if running.is_some() && !self.group_running(&format!("@shared:{id}")) {
            // It is still on its way: what it shows stays until it is through,
            // and one that shows nothing makes room for the next.
            if !self.shows_inside(id) {
                self.retire_group(id, None)?;
                self.bound_group_successor_wait(id, &specification.members);
            }
            return Ok(false);
        }
        if running.is_some() {
            let switch = match self.switch_beside(id, &specification) {
                Some(switch) => switch,
                None => return Ok(false),
            };
            match switch {
                GroupSwitch::MakeBeforeBreak if waiting_for_separate_retirement => {}
                GroupSwitch::MakeBeforeBreak => {
                    #[cfg(test)]
                    seam::started(id);
                    // One that cannot start now is asked for again.
                    self.candidate_started(id)?;
                }
                GroupSwitch::Apart => {
                    self.keep_apart(id, &names);
                    return Ok(false);
                }
                GroupSwitch::BreakBeforeMake => {
                    self.retire_group(id, self.no_room(id))?;
                    self.release_displaced(id, &names, self.no_room(id))?;
                }
            }
            self.bound_group_successor_wait(id, &specification.members);
            return Ok(false);
        }
        if names.iter().any(|name| self.shown_outside(id, name)) {
            // Transition 1 of decision `shared/auto-topology`: outputs of a
            // new Shared process still show their previous processes. A
            // candidate prepares next to them and takes them off after its
            // first frames; without room for it they go first.
            let switch = match self.switch_beside(id, &specification) {
                Some(switch) => switch,
                None => return Ok(false),
            };
            match switch {
                GroupSwitch::MakeBeforeBreak if waiting_for_separate_retirement => {}
                GroupSwitch::MakeBeforeBreak => {
                    #[cfg(test)]
                    seam::started(id);
                    self.candidate_started(id)?;
                }
                GroupSwitch::Apart => {
                    self.keep_apart(id, &names);
                    return Ok(false);
                }
                GroupSwitch::BreakBeforeMake => {
                    self.release_displaced(id, &names, self.no_room(id))?;
                }
            }
            self.bound_group_successor_wait(id, &specification.members);
            return Ok(false);
        }
        if let Err(error) = self.recovery.require_group_capability() {
            // A retiring generation or displaced owner still has to leave.
            let key = format!("@shared:{id}");
            if self.groups.contains_key(id)
                || self.audio.contains_key(&key)
                || self.recovery.has_output(&key)
                || names.iter().any(|name| self.held_outside(id, name))
            {
                return Ok(false);
            }
            return Err(error);
        }
        #[cfg(test)]
        if seam::group_launch_assumed() {
            // CPU fixtures cannot launch a root: the launch is recorded.
            if !self.group_launch_ready(id, &specification.members) {
                return Ok(false);
            }
            seam::launched(id, &specification);
            return Ok(true);
        }
        #[cfg(test)]
        if seam::group_launch_fails() && self.group_launch_ready(id, &specification.members) {
            anyhow::bail!("test: the group root cannot be spawned");
        }
        if !self.group_launch_ready(id, &specification.members) {
            return Ok(false);
        }
        // Runtime marker before any child, as for an accepted Start.
        if !self.launch_marker_ready()? || !self.admit_launch(&names)? {
            return Ok(false);
        }
        for member in &specification.members {
            self.state.recovered(&member.output);
        }
        self.spawn_group(specification)?;
        Ok(true)
    }

    /// `Ok(true)`: launched or no longer wanted; `Ok(false)`: still waiting.
    fn launch_output(&mut self, name: &str) -> Result<bool> {
        let Some(assignment) = self.desired.get(name).cloned() else {
            return Ok(true);
        };
        if !self.enabled.contains(name) || self.desired_group_of(name).is_some() {
            return Ok(true);
        }
        if let Some(member) = self.member_retirement_on(name)
            && member_recovery_needed(member)
        {
            let address = member.expected.address.clone();
            self.fail_shared_member_handoff(&address)?;
            return Ok(false);
        }
        self.retire_stale_output_candidate(name);
        if self.superseded_candidate_doubted(name) {
            self.fail_waiting(name, crate::manager::OutputRecoveryRequired::MESSAGE);
            return Ok(false);
        }
        if self.superseded_candidate_holds_output(name) {
            // Drop a launch that needs no new process. The live transaction
            // still waits for retirement in settle_transactions.
            return Ok(
                !self.output_requires_recovery(name) && self.output_shows_wanted_assignment(name)
            );
        }
        let owners = self.owners(name);
        let requires_recovery = self.output_requires_recovery(name);
        if owners.conflicting && !requires_recovery {
            return Ok(false);
        }
        let matching_active = self.active.get(name).filter(|worker| {
            self.output_worker_matches(worker, &assignment)
                && self
                    .state
                    .outputs
                    .get(name)
                    .and_then(|output| output.confirmed.as_ref())
                    == Some(&assignment)
        });
        let member_shows = self.group_member_shows(name, &assignment);
        // Retirement can require recovery after queuing. Only an owner of
        // the wanted assignment can finish without launching a replacement.
        if requires_recovery {
            let matching_owner = matching_active.filter(|_| {
                matches!(
                    owners.showing,
                    Some(Owner::Independent {
                        slot: IndependentSlot::Active,
                        ..
                    })
                )
            });
            if self.output_launch_in_progress(&assignment, &owners) {
                return Ok(false);
            }
            if matching_owner.is_some_and(|worker| worker.stage != Stage::Active) {
                return Ok(false);
            }
            if !self.commit_shown_transaction(name) {
                self.fail_recovery_blocked_launch(&Launch::Output(name.to_owned()));
                return Ok(false);
            }
            return Ok(true);
        }
        if member_shows && !self.loses_its_process(name) {
            // A running group member shows it already, as a running
            // independent worker would (review K6-4: a rolled-back separate
            // process leaves the member showing the restored assignment).
            return Ok(true);
        }
        if matches!(owners.preparing, Some(Owner::Member { .. })) {
            // The member is preparing the wanted assignment (decision
            // `shared/output-owners`). Its frame settles the transaction
            // unless the refusal cache still requires a separate process.
            return Ok(!self.refused(&assignment, &super::topology::ProjectFacts::default()));
        }
        if !self.candidates.contains_key(name) && self.live_member(name).is_some() {
            // A Shared process that the plan took the output out of still shows
            // it: its content was refused there, or it committed after the change
            // was accepted. Its picture stays until the next process has one.
            if !self.output_audio_launch_ready(&assignment) {
                return Ok(false);
            }
            return self.start_separate(name, assignment);
        }
        if self.output_held_by_group(name) || self.candidates.contains_key(name) {
            return Ok(false);
        }
        if self
            .active
            .get(name)
            .is_some_and(|worker| !live_independent_worker(worker))
        {
            return Ok(false);
        }
        if matching_active.is_some() {
            return Ok(true);
        }
        if self.recovery.partial_output(name)
            || self.quarantine.iter().any(|worker| worker.output == name)
            || (!self.active.contains_key(name) && self.recovery.has_output(name))
            || !self.output_audio_launch_ready(&assignment)
        {
            return Ok(false);
        }
        self.start_output_candidate(&assignment)?;
        Ok(true)
    }

    fn output_launch_in_progress(
        &self,
        assignment: &Assignment,
        owners: &OutputOwners<'_>,
    ) -> bool {
        let name = &assignment.output;
        let member_can_show = || {
            !self.pointer_needs_separate(assignment)
                && !self.refused(assignment, &super::topology::ProjectFacts::default())
        };
        // A preparing owner already matches the desired assignment.
        if matches!(owners.preparing, Some(Owner::Independent { .. }))
            || (matches!(owners.preparing, Some(Owner::Member { .. })) && member_can_show())
        {
            return true;
        }
        // The first frame moves a candidate to showing before its handoff commits.
        match owners.showing {
            Some(Owner::Independent {
                slot: IndependentSlot::Candidate,
                ..
            }) => self
                .candidates
                .get(name)
                .is_some_and(|worker| self.independent_candidate_wanted(name, worker)),
            Some(Owner::Member {
                id, slot, index, ..
            }) => {
                let groups = match slot {
                    GroupSlot::Running => &self.groups,
                    GroupSlot::Candidate => &self.group_candidates,
                };
                groups.get(id).is_some_and(|group| {
                    group.members.get(index).is_some_and(|member| {
                        (slot == GroupSlot::Candidate || member.stage == MemberStage::Confirming)
                            && group.effective_assignment(member) == assignment
                            && self.generation_serves(&group.worker, assignment)
                            && member_can_show()
                    })
                })
            }
            _ => false,
        }
    }

    /// Starts the process of the independent `assignment` as the candidate
    /// of its output: a new restart episode, the runtime marker, a ticket and
    /// the worker. A spawn failure fails the ticket and is the error.
    pub(crate) fn start_output_candidate(&mut self, assignment: &Assignment) -> Result<()> {
        let name = assignment.output.as_str();
        // Topology detach and audio handover can bypass `launch_owed`.
        // Preserve the debt during retirement (decision `manager/sigterm-exit-reflects-cleanup`).
        if self.recovery.shutdown_started() {
            return Ok(());
        }
        ensure!(
            !self.output_requires_recovery(name),
            crate::manager::OutputRecoveryRequired
        );
        if !self.launch_marker_ready()? || !self.admit_launch(&[name.to_owned()])? {
            return Ok(());
        }
        let ticket = self.state.begin(assignment.clone(), Instant::now())?;
        if let Err(error) = self.spawn_output_candidate(assignment, ticket) {
            self.cancel_controller_candidate(name);
            self.state.cancel(name);
            self.state.failed(
                name,
                wlr_control::protocol::ProblemCode::LaunchFailed,
                &bounded(&error),
            )?;
            return Err(error);
        }
        Ok(())
    }

    /// Launches and stores the independent candidate for an open ticket.
    pub(in crate::manager_runtime) fn spawn_output_candidate(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
    ) -> Result<()> {
        let name = assignment.output.as_str();
        #[cfg(test)]
        {
            if let Some(mut worker) = seam::take_output_candidate(name) {
                // The CPU fixture cannot launch a worker: it hands one in.
                worker.ticket = ticket;
                worker.transaction_revision = self.rejections.owed(name);
                worker.launched.sound = self.wallpaper_audio_for(assignment);
                worker.launched.files = Some(
                    crate::manager_runtime::topology_refusals::FilesVersion::of(assignment),
                );
                worker.sequence = 0;
                worker.stage = Stage::Launched;
                worker.launched.takes_pointer = self.assignment_pointer_use(assignment).takes();
                worker.launched.pointer_enabled =
                    worker.launched.takes_pointer && self.pointer_wanted(assignment);
                self.candidates.insert(name.to_owned(), worker);
                return Ok(());
            }
            if seam::separate_started(name, ticket) {
                return Ok(());
            }
        }
        let worker = self.spawn(assignment, ticket)?;
        self.candidates.insert(name.to_owned(), worker);
        Ok(())
    }

    /// Releases touched members with no replacement to prepare or no picture
    /// to keep. A merge chooses when to detach a showing member.
    fn release_separating(
        &mut self,
        id: &str,
        next: &Desired,
        touched: &BTreeSet<String>,
        failures: &mut ExecutionFailures<'_>,
    ) {
        let Some(group) = self.groups.get(id).filter(|group| !group_retiring(group)) else {
            return;
        };
        let detach: Vec<_> = group
            .members
            .iter()
            .enumerate()
            .filter_map(|(index, member)| {
                let address = &member.expected.address;
                let name = &address.output;
                if member.stop_requested || !touched.contains(name) {
                    return None;
                }
                let moving = next.group_of(name).is_some_and(|target| target.id != id);
                let showing = matches!(self.owners(name).showing,
                    Some(Owner::Member { address: showing, .. }) if showing == address);
                (!self.enabled.contains(name)
                    || !next.assignments.contains_key(name)
                    || (moving && !showing))
                    .then_some(index)
            })
            .collect();
        for index in detach {
            let step = self.detach_member(id, index, None).map(drop);
            let output = &self.groups[id].members[index].expected.address.output;
            failures.record([output], step);
        }
    }

    /// Revokes an independent candidate superseded by the accepted assignment
    /// (decision `shared/output-owners`). Its process remains tracked until exit.
    /// The manager can retire both workers while the old visual withdrawal is pending.
    pub(in crate::manager_runtime) fn retire_stale_output_candidate(&mut self, name: &str) {
        if let Some(ticket) = self.revoke_stale_output_candidate(name) {
            self.stop_revoked_output_candidate(name, ticket);
        }
    }

    pub(in crate::manager_runtime) fn revoke_stale_output_candidate(
        &mut self,
        name: &str,
    ) -> Option<Ticket> {
        self.bound_retiring_candidate_wait(name);
        let worker = self.candidates.get(name).filter(|worker| {
            live_independent_worker(worker)
                && !self.recovery.closed(worker.ticket)
                && (!worker.stage.irreversible_handoff()
                    || (worker.stage == Stage::AudioHandoff
                        && self.controller_withdrawal_pending(name)))
                && !self.independent_candidate_wanted(name, worker)
                && !self.candidate_holds_the_only_picture(name)
        })?;
        let ticket = worker.ticket;
        self.state.cancel_ticket(name, ticket);
        Some(ticket)
    }

    pub(in crate::manager_runtime) fn stop_revoked_output_candidate(
        &mut self,
        name: &str,
        ticket: Ticket,
    ) {
        if self
            .candidates
            .get(name)
            .is_some_and(|worker| worker.ticket == ticket)
            && let Some((name, mut worker)) = self.candidates.remove_entry(name)
        {
            self.retire_superseded_worker(&name, &mut worker);
            self.candidates.insert(name, worker);
        }
    }

    /// An already-retiring candidate has lost its role but can hold an output
    /// that a later accepted change needs. Reuse its original stop window.
    pub(in crate::manager_runtime) fn bound_retiring_candidate_wait(&mut self, name: &str) {
        if self.recovery.shutdown_started() || !self.output_waits(name) {
            return;
        }
        if let Some(worker) = self.candidates.get_mut(name)
            && !worker.superseded()
            && (!live_independent_worker(worker) || self.recovery.closed(worker.ticket))
        {
            worker.mark_superseded();
            self.state.cancel_ticket(name, worker.ticket);
        }
        for worker in self.quarantine.iter_mut().filter(|worker| {
            worker.output == name && worker.candidate_retirement == CandidateRetirement::Quarantined
        }) {
            worker.mark_superseded();
            // Its own deadline is behind it: the doubt bounds this new wait.
            if self.recovery.doubt(worker.ticket.request).is_some() {
                worker.deadline = None;
            }
        }
    }

    pub(in crate::manager_runtime) fn member_replacement_wanted(
        &self,
        name: &str,
        worker: &Worker,
    ) -> bool {
        self.desired_group_of(name).is_none() && self.independent_candidate_wanted(name, worker)
    }

    fn recovering_member_handoff(&self, name: &str) -> bool {
        !self.rejections.owes(name)
            && !self.output_requires_recovery(name)
            && !self.output_held_by_group(name)
            && self.candidates.get(name).is_some_and(|worker| {
                worker.replaces_member
                    && worker.stage == Stage::Confirming
                    && matches!(
                        self.owners(name).showing,
                        Some(Owner::Independent { slot: IndependentSlot::Candidate, ticket })
                            if ticket == worker.ticket
                    )
                    && self.member_replacement_wanted(name, worker)
            })
    }

    pub(in crate::manager_runtime) fn stop_superseded_candidate(
        &mut self,
        name: &str,
        worker: &mut Worker,
    ) {
        self.state.cancel_ticket(name, worker.ticket);
        self.retire_superseded_worker(name, worker);
    }

    fn retire_superseded_worker(&mut self, name: &str, worker: &mut Worker) {
        let Some(leave) = self.superseded_may_leave(name, worker) else {
            return;
        };
        eprintln!("manager output {name}: a superseded candidate retires");
        worker.mark_superseded();
        self.cancel_controller_candidate(name);
        if let Err(error) = stop_worker(worker, leave) {
            eprintln!("manager output {name}: retiring superseded candidate: {error:#}");
        }
    }

    /// Starts the separate process of `name` next to its running Shared
    /// member (decision `shared/refusal-cache`, make-before-break): its
    /// ticket takes the output's candidate slot, the member keeps the
    /// running one until this process presents.
    fn start_separate(&mut self, name: &str, assignment: Assignment) -> Result<bool> {
        if self.recovery.partial_output(name)
            || self.quarantine.iter().any(|worker| worker.output == name)
            || self.recovery.has_output(name)
        {
            return Ok(false);
        }
        ensure!(
            !self.output_requires_recovery(name),
            crate::manager::OutputRecoveryRequired
        );
        if !self.launch_marker_ready()? || !self.admit_launch(&[name.to_owned()])? {
            return Ok(false);
        }
        let ticket = self
            .state
            .begin_candidate(assignment.clone(), Instant::now())?;
        if let Err(error) = self.spawn_output_candidate(&assignment, ticket) {
            self.cancel_controller_candidate(name);
            self.state.cancel_candidate(name, ticket);
            self.state.failed(
                name,
                wlr_control::protocol::ProblemCode::LaunchFailed,
                &bounded(&error),
            )?;
            return Err(error);
        }
        Ok(true)
    }

    /// Sends one user property value to the root of running group `id`,
    /// remembered for the root's `property` result like an output's.
    pub(crate) fn send_group_property(
        &mut self,
        id: &str,
        name: &str,
        value: wlr_content::PropertyValue,
        preview: bool,
        revisions: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        let key = format!("@shared:{id}");
        let group = self
            .groups
            .get_mut(id)
            .with_context(|| format!("Shared group {id} has no running process"))?;
        super::properties::send_change(
            &mut group.worker,
            &mut self.live_properties,
            &key,
            name,
            value,
            preview,
            revisions,
        )
    }

    /// Records a successful send and reports whether confirmed state changed.
    fn record_group_property(&mut self, id: &str, next: &Desired, name: &str) -> bool {
        let Some(group) = self.groups.get_mut(id) else {
            return false;
        };
        let mut confirmed_changed = false;
        for member in &group.members {
            let output = &member.expected.address.output;
            if member.stop_requested || next.group_of(output).is_none_or(|group| group.id != id) {
                continue;
            }
            let value = next.assignments[output].properties.get(name);
            let record = |assignment: &mut Assignment| {
                if assignment.properties.get(name) == value {
                    return false;
                }
                if let Some(value) = value {
                    assignment.properties.insert(name.to_owned(), value.clone());
                } else {
                    assignment.properties.remove(name);
                }
                true
            };
            record(
                group
                    .terminal
                    .effective_assignments
                    .entry(output.clone())
                    .or_insert_with(|| member.expected.assignment.clone()),
            );
            if let Some(state) = self.state.outputs.get_mut(output) {
                if member.committed {
                    if let Some(confirmed) = &mut state.confirmed {
                        confirmed_changed |= record(confirmed);
                    }
                } else if let Some(pending) = &mut state.pending
                    && pending.ticket == member.expected.address.ticket
                {
                    record(&mut pending.assignment);
                }
            }
        }
        confirmed_changed
    }

    /// Saves the result of live sends under the revision that accepted their intent.
    fn persist_live_group_confirmed(&mut self) -> Result<()> {
        let bytes = self
            .store
            .read()?
            .context("accepted intent missing from Store")?;
        let mut document: Value = serde_json::from_slice(&bytes)?;
        document["confirmed"] = serde_json::from_slice(&self.state.confirmed().encode()?)?;
        match self.write_store(&mut document)? {
            Durability::Durable => Ok(()),
            Durability::VisibleNotSynced(reason) => {
                self.uncertain = true;
                bail!("live property confirmation is visible but durability is unknown: {reason}")
            }
        }
    }
}

/// The member kept its output past the detach deadline, and nobody has
/// answered that yet.
fn member_recovery_needed(member: &GroupMember) -> bool {
    member
        .doubt
        .as_ref()
        .is_some_and(|doubt| doubt.stands_for(&member.expected.address.output))
}

fn refusal(code: ErrorCode, message: impl Into<String>) -> anyhow::Error {
    control::Refusal::new(code, message.into()).into()
}

impl Server {
    /// The command core for every command that involves a Shared group:
    /// `apply` of a Shared document, `start`/`stop`/`recover` while groups are
    /// desired or still run, and an independent `apply` of an output a group
    /// member still holds. `Ok(false)`: the command is independent only and
    /// takes the ordinary path (groups stay as they are).
    pub(in crate::manager_runtime) fn shared_request_with_subset(
        &mut self,
        conn: &mut control::ControlConn<'_>,
        stop: &wlr_platform::StopToken,
        command: &ManagerCommand,
        startup_subset: Option<&BTreeSet<String>>,
        held: &BTreeSet<String>,
        blocked_sound_outputs: &BTreeSet<String>,
    ) -> Result<bool> {
        let selected = command.outputs();
        let removed = command.removed().cloned().unwrap_or_default();
        // One way for whatever the settings ask for, with Shared processes or
        // without.
        let from_settings = matches!(
            command,
            ManagerCommand::Apply {
                origin: ApplyOrigin::Settings,
                ..
            }
        );
        self.check_removal(&removed)?;
        let restore = matches!(
            command,
            ManagerCommand::Apply {
                origin: ApplyOrigin::Restore,
                ..
            }
        );
        let incoming = command
            .config()
            .map(|config| {
                let bytes = serde_json::to_vec(config)?;
                if restore {
                    RuntimeConfig::parse_saved(&bytes)
                } else {
                    RuntimeConfig::parse(&bytes)
                }
                .map_err(|error| refusal(ErrorCode::InvalidRequest, format!("{error:#}")))
            })
            .transpose()?;
        let selects = |name: &str| selected.is_none_or(|set| set.contains(name));
        let current = self.desired_edit();
        let process_outputs = selected
            .filter(|_| {
                matches!(
                    command,
                    ManagerCommand::Start { .. } | ManagerCommand::Recover { .. }
                )
            })
            .map(|names| {
                let mut affected = names.clone();
                affected.extend(
                    names
                        .iter()
                        .filter_map(|name| current.group_of(name))
                        .flat_map(|group| &group.members)
                        .filter(|name| self.enabled.contains(*name))
                        // `start` answers no requirement, least of all a peer's.
                        .filter(|name| {
                            matches!(command, ManagerCommand::Recover { .. })
                                || !self.output_requires_recovery(name)
                        })
                        .cloned(),
                );
                affected
            });
        // A wallpaper chosen again restarts its process, as `recover` does: the
        // peers it shows on come along.
        let chosen = self.chosen_again(command)?;
        let mut again = chosen.clone();
        if let Some(RuntimeConfig::Independent(config)) = &incoming {
            again.extend(
                config
                    .assignments
                    .iter()
                    .filter(|assignment| chosen.contains(&assignment.output))
                    .filter(|assignment| {
                        current.assignments.get(&assignment.output) == Some(*assignment)
                    })
                    .filter_map(|assignment| current.group_of(&assignment.output))
                    .flat_map(|group| &group.members)
                    .filter(|name| {
                        self.enabled.contains(*name) && self.output_requires_recovery(name)
                    })
                    .cloned(),
            );
        }
        // The outputs whose requirement this command answers.
        let answered: BTreeSet<String> = match (&incoming, command) {
            (Some(RuntimeConfig::Independent(config)), _) => config
                .assignments
                .iter()
                .filter(|assignment| selects(&assignment.output))
                .filter(|assignment| {
                    // A choice starts anew also with the same wallpaper.
                    let chosen = command.chosen();
                    chosen.is_some_and(|chosen| chosen.contains(&assignment.output))
                        || current.assignments.get(&assignment.output) != Some(*assignment)
                })
                .map(|assignment| assignment.output.clone())
                .chain(again.iter().cloned())
                .collect(),
            (_, ManagerCommand::Recover { .. }) => process_outputs
                .clone()
                .unwrap_or_else(|| current.assignments.keys().cloned().collect()),
            (_, ManagerCommand::Start { outputs: Some(_) }) => {
                let names = current.assignments.keys();
                names.filter(|name| selects(name)).cloned().collect()
            }
            _ => BTreeSet::new(),
        };
        // An `apply` with a `manager` section plans with the setting it
        // brings (review K0-1 of decision `protocol/v2-without-groups`): a
        // change of `shared_processes` or `pointer` is part of the same
        // transition, and its fallback is the previous setting.
        let settings = command
            .config()
            .map(|config| {
                crate::config::power::ManagerPower::from_document(config)
                    .map_err(|error| refusal(ErrorCode::InvalidRequest, format!("{error:#}")))
            })
            .transpose()?
            .flatten();
        let previous_settings = self.desktop.manager();
        let next_settings = settings.unwrap_or(previous_settings);
        let setting_changes = next_settings.shared_processes != previous_settings.shared_processes
            || next_settings.pointer != previous_settings.pointer;
        // The topology the command leads to (decision `shared/auto-topology`):
        // a command whose outputs end in a Shared process, or leave one, takes
        // this core; one that touches only separate outputs takes the
        // ordinary path.
        let (planned, enabled, launchable) = {
            let mut assignments = current.assignments.clone();
            let mut enabled = self.enabled.clone();
            match &incoming {
                Some(RuntimeConfig::Independent(config)) => {
                    for assignment in &config.assignments {
                        assignments.insert(assignment.output.clone(), assignment.clone());
                        if selects(&assignment.output) {
                            enabled.insert(assignment.output.clone());
                        }
                    }
                }
                Some(RuntimeConfig::Shared(_)) => {}
                None => match selected {
                    Some(names) => enabled.extend(names.iter().cloned()),
                    None => enabled.extend(assignments.keys().cloned()),
                },
            }
            if let Some(subset) = startup_subset {
                enabled.clone_from(subset);
            }
            assignments.retain(|name, _| !removed.contains(name));
            enabled.retain(|name| !removed.contains(name));
            let launchable = (restore || !blocked_sound_outputs.is_empty()).then(|| {
                enabled
                    .iter()
                    .filter(|name| !held.contains(*name))
                    .filter(|name| !blocked_sound_outputs.contains(*name))
                    .cloned()
                    .collect::<BTreeSet<_>>()
            });
            let plan_outputs = launchable.as_ref().unwrap_or(&enabled);
            if restore && plan_outputs.is_empty() {
                return Ok(false);
            }
            let planned = self.planned_with(&assignments, plan_outputs, next_settings, &answered);
            (planned, enabled, launchable)
        };
        let recovers_handoff = |name: &str| {
            matches!(command, ManagerCommand::Recover { .. })
                && self.recovering_member_handoff(name)
        };
        let grouped = self.shared_desired.is_some()
            || !self.groups.is_empty()
            || !self.launches().is_empty()
            || !planned.groups.is_empty()
            || setting_changes
            || from_settings
            || self.candidates.keys().any(|name| recovers_handoff(name));
        match &incoming {
            Some(RuntimeConfig::Independent(config)) => {
                if !grouped {
                    return Ok(false);
                }
                // A changed output of a Shared process stays in it or leaves
                // it as the plan says (transitions 1 and 2).
                let concerned = config.assignments.iter().any(|assignment| {
                    let name = &assignment.output;
                    current.group_of(name).is_some()
                        || planned.group_of(name).is_some()
                        || self.output_held_by_group(name)
                        || self.launch_owed_for(name)
                });
                if !concerned && !setting_changes && !from_settings {
                    return Ok(false);
                }
            }
            Some(RuntimeConfig::Shared(_)) => {}
            None => {
                if !grouped {
                    return Ok(false);
                }
                // A set of separate outputs only takes the ordinary path.
                if let Some(names) = selected
                    && names.iter().all(|name| {
                        current.group_of(name).is_none()
                            && planned.group_of(name).is_none()
                            && !self.output_held_by_group(name)
                            && !recovers_handoff(name)
                    })
                {
                    return Ok(false);
                }
            }
        }
        let activation = match command {
            ManagerCommand::Apply { .. } => Some(Activation::Apply),
            ManagerCommand::Start { .. } => Some(Activation::Start),
            ManagerCommand::Recover { .. } => Some(Activation::Recover),
            ManagerCommand::Stop { .. } => None,
            _ => bail!(
                "unknown manager command {} next to Shared processes",
                command.name()
            ),
        };
        let known = |name: &str| {
            current.assignments.contains_key(name)
                || (activation.is_none()
                    && (self.output_held_independently(name) || self.output_held_by_group(name)))
        };
        if incoming.is_none()
            && let Some(name) = selected.into_iter().flatten().find(|name| !known(name))
        {
            return Err(refusal(
                ErrorCode::UnknownOutput,
                format!(
                    "no {} assignment or owned output for {name}",
                    command.name()
                ),
            ));
        }
        let mut touched = match &incoming {
            // A request or saved file carries only independent assignments.
            // Only the topology plan builds groups.
            Some(RuntimeConfig::Shared(_)) => {
                return Err(refusal(
                    ErrorCode::Internal,
                    "a desired document with groups reached the command core",
                ));
            }
            Some(RuntimeConfig::Independent(config)) => {
                let touched: BTreeSet<String> = config
                    .assignments
                    .iter()
                    .map(|assignment| &assignment.output)
                    .filter(|name| selects(name))
                    .filter(|name| launchable.as_ref().is_none_or(|set| set.contains(*name)))
                    .cloned()
                    .collect();
                ensure!(
                    !touched.is_empty()
                        || self.pending_wallpapers.is_some()
                        || command.sets_manager(),
                    control::Refusal::new(
                        ErrorCode::UnknownOutput,
                        "no selected output assignments"
                    )
                );
                touched
            }
            None => {
                // `start` and `recover` of an output of a Shared process
                // concern its enabled members: recover restarts it (decision
                // `shared/member-failure-is-group-failure`), and every output
                // it shows gets its `transaction` (transition 4 of decision
                // `shared/auto-topology`). `stop` takes only its outputs off
                // (`Release`): the others keep running.
                let selection = process_outputs.as_ref().or(selected);
                match selection {
                    Some(names) => names.clone(),
                    None => current
                        .assignments
                        .keys()
                        .cloned()
                        .chain(self.groups.values().flat_map(|group| {
                            group
                                .members
                                .iter()
                                .map(|member| member.expected.address.output.clone())
                        }))
                        .collect(),
                }
            }
        };
        if activation == Some(Activation::Recover) && selected.is_none() {
            // An implicit recover skips steady independent owners (decision
            // `manager/recover-all-skips-healthy-outputs`).
            touched.retain(|name| {
                current.group_of(name).is_some()
                    || planned.group_of(name).is_some()
                    || self.output_held_by_group(name)
                    || !self.healthy_running_output(name)
            });
            if touched.is_empty() {
                ensure!(
                    !current.assignments.is_empty(),
                    control::Refusal::new(
                        ErrorCode::UnknownOutput,
                        "no selected output assignments"
                    )
                );
                return conn.finish(self).map(|()| true);
            }
        }
        touched.extend(again.iter().cloned());
        // Changes to the desired topology brought by settings can pass the
        // recovery check (review K0-1). Same-id relaunches join the command
        // at commit without granting this recovery exception.
        let settings_outputs = if setting_changes {
            super::rejection::process_changes(
                &current,
                &planned,
                launchable.as_ref().unwrap_or(&enabled),
            )
        } else {
            BTreeSet::new()
        };
        touched.extend(settings_outputs.iter().cloned());
        if activation == Some(Activation::Start) && selected.is_none() {
            // The others start; one that needs `recover` says so in the status.
            let blocked = |name: &String| self.launch_stop(name).is_some();
            if !touched.iter().all(blocked) {
                touched.retain(|name| !blocked(name));
            }
        }
        if let Some(activation) = activation {
            self.check_transition(activation, &planned, &touched, &again, &settings_outputs)?;
        }
        let offer = self
            .revision
            .checked_add(1)
            .context("manager revision exhausted")?;
        ensure!(
            conn.offer(offer, "pending shared intent; not readiness", stop)?,
            control::Refusal::new(ErrorCode::NotAccepted, "shared manager intent not accepted")
        );
        ensure!(
            !stop.is_stopped(),
            control::Refusal::new(
                ErrorCode::Terminating,
                "manager shutdown cancelled group request"
            )
        );
        if activation.is_none() {
            let failures = self.stop_selection(&current, &touched, selected.is_none(), offer)?;
            self.track_shared_removal(offer, &touched, failures);
            return conn.finish(self).map(|()| true);
        }
        if activation == Some(Activation::Recover) {
            // Recover clears the recovery requirement of the members that
            // have one. A healthy member is left alone (decision `groups/recover-clears-only-affected-members`).
            for name in &touched {
                self.recover_output(name);
            }
        }
        if startup_subset.is_some() {
            ensure!(
                activation == Some(Activation::Apply) && selected.is_none(),
                "private automatic subset is startup Apply only"
            );
        }
        // The peers of a wallpaper chosen again start anew with it.
        let mut chosen_now = command.chosen().cloned().unwrap_or_default();
        chosen_now.extend(again.iter().cloned());
        let intent = Intent {
            touched,
            again,
            start: true,
            asked: match activation {
                Some(Activation::Start) if selected.is_some() => Asked::Start,
                Some(Activation::Start) => Asked::StartAll,
                Some(Activation::Recover) => Asked::Recover,
                _ => Asked::Edit,
            },
            chosen: chosen_now,
        };
        if activation == Some(Activation::Recover) {
            // Recovery changed the output state after planning.
            let revisions = self.commit_desired(&planned, enabled, &intent)?;
            conn.finish_with_property_revisions(self, revisions)?;
        } else {
            let confirmed = self.take_confirmed(&removed);
            let prepared = self.prepare_desired_with_settings(
                CommitTopology::Planned(&planned),
                enabled,
                &intent,
                settings,
                launchable.as_ref(),
                blocked_sound_outputs,
            );
            let work = match prepared {
                Ok(work) => work,
                Err(error) => {
                    if !self.uncertain {
                        self.restore_confirmed(confirmed);
                    }
                    return Err(error);
                }
            };
            let revision = self.revision;
            let work = move |server: &mut Server| {
                if removed.is_empty() {
                    return work(server);
                }
                let mut failures = server.retire_removed(&removed);
                // First: what cannot be taken off is the failure of that output, and
                // the others go on.
                failures.merge(server.reconcile_removal(
                    &current,
                    &Intent {
                        touched: removed.clone(),
                        again: BTreeSet::new(),
                        start: false,
                        asked: Asked::Edit,
                        chosen: BTreeSet::new(),
                    },
                ));
                let revisions = work(server);
                server.track_shared_removal(revision, &removed, failures);
                revisions
            };
            if activation == Some(Activation::Apply) {
                conn.finish_before_worker_io(self, work)?;
            } else {
                let revisions = work(self);
                conn.finish_with_property_revisions(self, revisions)?;
            }
        }
        Ok(true)
    }

    /// Checks before the offer that the running state can be moved to `next`
    /// for the `touched` outputs: their content and the group capability.
    pub(in crate::manager_runtime) fn check_transition(
        &self,
        activation: Activation,
        next: &Desired,
        touched: &BTreeSet<String>,
        again: &BTreeSet<String>,
        settings_outputs: &BTreeSet<String>,
    ) -> Result<()> {
        let runtime = next.to_runtime().map_err(|error| {
            refusal(
                ErrorCode::InvalidRequest,
                format!("resulting desired state is invalid: {error:#}"),
            )
        })?;
        if let RuntimeConfig::Shared(shared) = &runtime {
            // The same content check (and codes) as the group commands.
            control::check_shared_content(shared, touched)?;
        }
        let groups: Vec<_> = next
            .groups
            .iter()
            .filter(|group| group.members.iter().any(|member| touched.contains(member)))
            .collect();
        if !groups.is_empty() {
            // A group is Scene: it needs the installation's workers (decision
            // 780). Checked first: without them no capability helps.
            self.installation
                .check(wlr_content::ProjectKind::Scene)
                .map_err(|why| {
                    refusal(
                        ErrorCode::PreflightFailed,
                        super::install::Installation::refusal(
                            wlr_content::ProjectKind::Scene,
                            &why,
                        ),
                    )
                })?;
            self.recovery
                .require_group_capability()
                .map_err(|error| refusal(ErrorCode::NotSupported, format!("{error:#}")))?;
        }
        if activation == Activation::Apply
            && settings_outputs.is_empty()
            && !self.changes_wallpaper_sound()
        {
            let applied = touched.iter().filter_map(|name| next.assignments.get(name));
            self.check_apply_starts_something(applied, again)?;
        }
        // What runs or ends on an output now, or a requirement of `recover`, is
        // no reason to refuse: the launch waits, and the change ends by the
        // record of the output (decision `manager/launches-are-computed`).
        for name in touched {
            if next.group_of(name).is_none()
                && let Some(assignment) = next.assignments.get(name)
            {
                self.check_content(assignment)?;
            }
        }
        Ok(())
    }

    /// Accepted `next` desired state with `enabled`: saved durably, then the
    /// running state follows it ([`Self::reconcile`]). On a Store failure the
    /// previous intent stays in memory.
    pub(crate) fn commit_desired(
        &mut self,
        next: &Desired,
        enabled: BTreeSet<String>,
        intent: &Intent,
    ) -> Result<BTreeMap<String, u64>> {
        let work = self.prepare_desired_with_settings(
            CommitTopology::Assignments(&next.assignments),
            enabled,
            intent,
            None,
            None,
            &BTreeSet::new(),
        )?;
        Ok(work(self))
    }

    /// The settings and assignments go in the same Store write. Arm the
    /// setting's fallback after the write, before a new process can launch.
    pub(in crate::manager_runtime) fn prepare_desired_with_settings(
        &mut self,
        topology: CommitTopology<'_>,
        enabled: BTreeSet<String>,
        intent: &Intent,
        settings: Option<crate::config::power::ManagerPower>,
        launchable: Option<&BTreeSet<String>>,
        blocked_sound_outputs: &BTreeSet<String>,
    ) -> Result<impl FnOnce(&mut Server) -> BTreeMap<String, u64> + Send + use<>> {
        let previous = self.desired_edit();
        let before = (
            self.shared_desired.clone(),
            self.desired.clone(),
            self.enabled.clone(),
        );
        // The topology in effect, then the plan for the next state (decision
        // `shared/auto-topology`): the groups of `next` are the plan's.
        let current = self.desired_topology();
        let previous_settings = self.desktop.manager();
        let settings = settings.unwrap_or(previous_settings);
        let plan_outputs = launchable.unwrap_or(&enabled);
        let replanned;
        let next = match topology {
            CommitTopology::Assignments(assignments) => {
                let mut answered = intent.again.clone();
                answered.extend(self.renewed_outputs(assignments));
                replanned = self.planned_with(assignments, plan_outputs, settings, &answered);
                &replanned
            }
            CommitTopology::Planned(planned) => planned,
        };
        let sharing_changed = settings.shared_processes != previous_settings.shared_processes;
        let pointer_changed = settings.pointer != previous_settings.pointer;
        // An edit can move another output even when its assignment stays the same.
        let topology_outputs = super::rejection::process_changes(&previous, next, plan_outputs);
        let mut pointer_outputs = BTreeSet::new();
        if pointer_changed {
            pointer_outputs.extend(
                plan_outputs
                    .iter()
                    .filter(|name| previous.assignments.contains_key(*name))
                    .filter(|name| {
                        next.assignments.get(*name).is_some_and(|assignment| {
                            assignment.pointer && self.assignment_pointer_use(assignment).takes()
                        })
                    })
                    .cloned(),
            );
            if !sharing_changed {
                pointer_outputs.extend(topology_outputs.iter().cloned());
            }
        }
        let named = &intent.touched;
        let mut touched = named.clone();
        touched.extend(topology_outputs.iter().chain(&pointer_outputs).cloned());
        if intent.start {
            let relaunches = self.relaunch_outputs(&previous, next, plan_outputs, &touched);
            touched.extend(relaunches);
        }
        // A process can still run for an output that was removed before: this
        // command is no longer about it.
        touched.retain(|name| {
            next.assignments.contains_key(name) || previous.assignments.contains_key(name)
        });
        let intent = Intent {
            touched,
            again: intent.again.clone(),
            start: intent.start,
            asked: intent.asked,
            chosen: intent.chosen.clone(),
        };
        if let Err(error) = self.set_desired(next) {
            (self.shared_desired, self.desired, self.enabled) = before;
            return Err(error);
        }
        let target = self.topology_of(next, plan_outputs);
        self.enabled = enabled;
        let runtime_active = (intent.start && !intent.touched.is_empty()) || self.runtime_active();
        let save = |server: &mut Self| server.persist_with_manager(settings, runtime_active);
        let saved = if intent.start {
            self.save_with_rejections(
                |server| server.arm_rejections(&previous, &before.2, &intent.touched),
                save,
            )
        } else {
            save(self)
        };
        if let Err(error) = saved {
            if !self.uncertain {
                (self.shared_desired, self.desired, self.enabled) = before;
            }
            return Err(error);
        }
        self.fail_blocked_wallpaper_outputs(blocked_sound_outputs);
        if sharing_changed {
            self.arm_shared_processes_rejection(
                previous_settings.shared_processes,
                settings.shared_processes,
                topology_outputs,
            );
        }
        if pointer_changed {
            self.arm_pointer_rejection(
                previous_settings.pointer,
                settings.pointer,
                pointer_outputs,
            );
        }
        // Every desired output has a state entry, as after the startup
        // import (`Server::restore`): a group launch clears and binds its
        // members there, and an output the compositor has not reported yet
        // stays `Unknown` until its member binds or waits (decision
        // `shared/apply-registers-group-outputs`).
        for name in self.desired.keys() {
            self.state.outputs.entry(name.clone()).or_default();
        }
        if intent.start {
            // Each touched output owes the new revision after its older
            // change ends (decision `protocol/superseded-change-failed`).
            self.owe_transactions(&intent.touched);
            self.follow_command(
                named,
                &intent.touched,
                &before.1,
                intent.asked,
                &intent.chosen,
            );
            // A new intent replaces the one whose failure required
            // recovery, as `recover` does.
            for name in &intent.touched {
                if previous.renews(next, name) || intent.again.contains(name) {
                    self.answer_recovery(name);
                }
            }
            // Accepted fresh intent; per-member extinction history remains durable.
            self.last_error = None;
        }
        let revoked: Vec<_> = reconciliation_outputs(&previous, next, &intent)
            .into_iter()
            .filter_map(|name| {
                let ticket = self.revoke_stale_output_candidate(&name)?;
                Some((name, ticket))
            })
            .collect();
        let actions = if intent.start {
            crate::manager_runtime::topology::diff_topology(&current, &target)
        } else {
            Vec::new()
        };
        let blocked_sound_outputs = blocked_sound_outputs.clone();
        Ok(move |server: &mut Server| {
            for (name, ticket) in revoked {
                server.stop_revoked_output_candidate(&name, ticket);
            }
            server.activate_topology(actions, &previous, &intent, &blocked_sound_outputs)
        })
    }

    fn activate_topology(
        &mut self,
        actions: Vec<crate::manager_runtime::topology::TopologyAction>,
        previous: &Desired,
        intent: &Intent,
        blocked_sound_outputs: &BTreeSet<String>,
    ) -> BTreeMap<String, u64> {
        // Outputs move between processes by the topology actions (merge,
        // detach); the processes that keep their outputs follow the next
        // state in `reconcile`, which also starts every owed launch.
        let moved = if blocked_sound_outputs.is_empty() {
            self.apply_topology(actions)
        } else {
            // Releasing a blocked member can fail independently of its siblings' launches.
            for (name, reason) in self.apply_topology_with_failures(actions).failures {
                if blocked_sound_outputs.contains(&name) {
                    eprintln!("manager output {name}: releasing blocked member: {reason}");
                } else if intent.touched.contains(&name) {
                    self.fail_stranded(
                        &[name].into(),
                        "moving output between processes",
                        &anyhow::anyhow!(reason),
                    );
                }
            }
            Ok(())
        };
        // The intent is saved and accepted: a failure of the topology
        // actions or of `reconcile` is not the command's answer (review H
        // N1) but ends the change of each touched output that has no launch
        // owed, whose event would otherwise never come (review H N24). An
        // output with a launch owed ends with that launch.
        if let Err(error) = moved {
            self.fail_stranded(&intent.touched, "moving outputs between processes", &error);
        }
        let mut revisions = BTreeMap::new();
        if let Err(error) = self.reconcile(previous, intent, &mut revisions) {
            self.fail_stranded(&intent.touched, "moving the running state", &error);
        }
        // A change the running state took live, or no change, ends here.
        self.settle_transactions();
        revisions
    }

    /// A failure after an accepted intent was saved: each `touched` output
    /// without an owed launch ends its change `failed`.
    fn fail_stranded(&mut self, touched: &BTreeSet<String>, what: &str, error: &anyhow::Error) {
        eprintln!(
            "manager: {what} to revision {} failed: {error:#}",
            self.revision
        );
        let stranded: Vec<String> = touched
            .iter()
            .filter(|name| !self.launch_owed_for(name))
            .cloned()
            .collect();
        self.fail_outputs(
            &stranded,
            wlr_control::protocol::RejectedCode::ActivationFailed,
            &bounded(error),
        );
    }

    /// Releases the selected Shared members for `stop` and `forget-output`.
    /// The root retires after its last member; a launch with no enabled
    /// members is cancelled. A root-wide failure concerns that process's
    /// selected outputs. A member stop failure concerns that member alone.
    pub(in crate::manager_runtime) fn stop_group_selection(
        &mut self,
        current: &Desired,
        touched: &BTreeSet<String>,
        nonce: u64,
    ) -> OutputFailures {
        let mut failures = OutputFailures::default();
        let mut ids: BTreeSet<String> = current.groups.iter().map(|g| g.id.clone()).collect();
        ids.extend(self.groups.keys().cloned());
        ids.extend(self.group_candidates.keys().cloned());
        for id in ids {
            let names: BTreeSet<String> = current
                .group(&id)
                .map(|group| group.members.clone())
                .into_iter()
                .flatten()
                .chain(
                    self.groups
                        .get(&id)
                        .into_iter()
                        .chain(self.group_candidates.get(&id))
                        .flat_map(|group| {
                            group
                                .members
                                .iter()
                                .map(|member| member.expected.address.output.clone())
                        }),
                )
                .collect();
            let stopped: Vec<_> = names.intersection(touched).collect();
            if stopped.is_empty() {
                continue;
            }
            for name in &stopped {
                self.enabled.remove(*name);
                self.end_pause(name);
            }
            let key = format!("@shared:{id}");
            self.stop_group_candidate_members(&id, touched, nonce, &mut failures);
            if let Some(group) = self.groups.get(&id) {
                for member in &group.members {
                    let address = &member.expected.address;
                    if !member.stop_requested && touched.contains(&address.output) {
                        self.state.cancel_ticket(&address.output, address.ticket);
                    }
                }
            }
            self.detach_members(
                (GroupSlot::Running, &id),
                nonce,
                |member| touched.contains(&member.expected.address.output),
                None,
                &mut ExecutionFailures::Outputs(&mut failures),
            );
            for worker in self
                .quarantine
                .iter_mut()
                .filter(|worker| worker.output == key)
            {
                let Some(leave) = Leave::already(worker) else {
                    continue;
                };
                if let Err(error) = stop_worker(worker, leave) {
                    failures.record(stopped.iter().copied(), &error);
                }
            }
        }
        failures
    }

    /// Stops the selected Shared members and independent owners, then saves
    /// the disabled intent. Owed launches of those outputs are dropped.
    fn stop_selection(
        &mut self,
        current: &Desired,
        touched: &BTreeSet<String>,
        everything: bool,
        nonce: u64,
    ) -> Result<OutputFailures> {
        let mut failures = self.stop_group_selection(current, touched, nonce);
        // A separating output may still have both owners.
        let mut names: BTreeSet<String> = touched
            .iter()
            .filter(|name| current.group_of(name).is_none() || self.output_held_independently(name))
            .cloned()
            .collect();
        if everything {
            names.extend(
                self.active
                    .keys()
                    .chain(self.candidates.keys())
                    .chain(self.quarantine.iter().map(|worker| &worker.output))
                    .chain(self.audio.keys())
                    .filter(|name| !name.starts_with("@shared:"))
                    .cloned(),
            );
        }
        let stopped = self.stop_outputs(&names);
        // Command delivery is not cleanup proof: keep every owner and save the
        // disabled intent even when a socket or exact stop signal failed.
        let saved = self.persist(None, self.runtime_active());
        if saved.is_ok() && stopped.is_err() {
            self.settle_transactions();
        }
        failures.merge(crate::web::finish(stopped, saved)?);
        Ok(failures)
    }
}

#[cfg(test)]
#[path = "../tests/manager/group_transitions.rs"]
mod tests;
