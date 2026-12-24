//! Transitions of decision `shared/auto-topology` end to end on the command
//! path (review K2b-1): the command, the plan, the topology actions and the
//! processes. The plan is a fixture planner that keeps a Shared process of
//! one output under its id, the rule K1's planner gives (`seam::plan_with`).
use super::output_sets::transactions;
use super::topology_detach::{
    bind, confirm, first_frame, hand_in, member, member_stopped, process, root, running,
};
use super::*;
use crate::manager_runtime::control::ControlConn;
use crate::manager_runtime::topology::{Environment, PlannedProcess, TopologyPlan};
use crate::manager_runtime::topology_apply::merge::seam as plan;
use wlr_control::protocol::{ProcessKind, SeparateReason, TransactionPhase};

/// "desk" keeps A (alone too, under its id) while the setting is on; B
/// joins it only with A's recipe.
pub(super) fn desk_planner() {
    plan::plan_with(
        |assignments: &std::collections::BTreeMap<String, Assignment>,
         environment: Environment,
         _: &dyn Fn(&Assignment) -> bool| {
            let recipe = |name: &str| {
                assignments.get(name).map(|assignment| {
                    let mut assignment = assignment.clone();
                    assignment.output.clear();
                    assignment.fps = 0;
                    assignment
                })
            };
            let mut processes = Vec::new();
            let mut desk = Vec::new();
            for name in assignments.keys() {
                let joins = environment.shared_processes
                    && (name == "A" || (name == "B" && recipe("B") == recipe("A")));
                if joins {
                    desk.push(name.clone());
                } else {
                    processes.push(PlannedProcess::Separate {
                        output: name.clone(),
                        reason: if environment.shared_processes {
                            SeparateReason::RecipeDiffers
                        } else {
                            SeparateReason::Disabled
                        },
                    });
                }
            }
            if !desk.is_empty() {
                processes.insert(
                    0,
                    PlannedProcess::Shared {
                        id: "desk".into(),
                        outputs: desk,
                    },
                );
            }
            TopologyPlan::from_iter(processes)
        },
    );
}

/// `set-assignment` B with another recipe while "desk" runs A and B: B gets
/// a process of its own (make-before-break), A keeps its root generation and
/// pid, its `process.id`, and gets no `transaction` event.
fn b_leaves_by_command() -> RuntimeFixture {
    desk_planner();
    let mut fixture = running();
    let mut peer = hand_in(&mut fixture, "B");
    let before = root(&fixture.base.server);
    let mut next = fixture.base.assignment("B");
    next.fps = 24;
    let server = &mut fixture.base.server;
    server.events = Default::default();
    run_accepted(server, apply_request(&[next], Some("B"), None))
        .expect("B's new wallpaper is accepted");
    assert_eq!(
        server.desired_edit().groups,
        [crate::manager_runtime::group_edit::GroupEntry {
            id: "desk".into(),
            members: vec!["A".into()],
        }]
    );
    // Make-before-break: B's own process prepares, its member still shows.
    assert!(server.candidates.contains_key("B"));
    assert!(!member(server, "B").stop_requested);
    first_frame(server, &mut peer, "B");
    assert!(member(server, "B").stop_requested);
    assert!(!member(server, "A").stop_requested, "A is not touched");
    member_stopped(&mut fixture, "B");
    let server = &mut fixture.base.server;
    confirm(server, &mut peer, "B");
    assert_eq!(root(server), before, "A's process was restarted");
    assert_eq!(member(server, "A").stage, MemberStage::Active);
    bind(server, "A");
    let a = process(server, "A");
    assert_eq!(a.id.0, "shared:desk", "A's process id is the same");
    assert_eq!(process(server, "B").id.0, "output:B");
    let events = transactions(server);
    assert!(
        events.iter().all(|(output, _)| output != "A"),
        "A got an event: {events:?}"
    );
    assert_eq!(events, [("B".to_owned(), TransactionPhase::Committed)]);
    // Back to the fixture's unbound member, whose stop the root reports as
    // `shared-member-unbound-cancelled`.
    let group = server.groups.get_mut("desk").unwrap();
    for member in &mut group.members {
        if member.expected.address.output == "A" {
            member.expected.current = None;
        }
    }
    fixture
}

#[test]
fn b_leaving_by_command_does_not_restart_a() {
    b_leaves_by_command();
}

/// The rule K1b-2 gives (`ProjectFacts::with_running`): a running Shared
/// process keeps only the outputs with the recipe it shows now, by the
/// recipes the server hands the plan ([`plan::running`]). Without them the
/// process keeps its first output by name, whatever it shows.
fn running_recipe_planner() {
    plan::plan_with(
        |assignments: &std::collections::BTreeMap<String, Assignment>,
         _: Environment,
         _: &dyn Fn(&Assignment) -> bool| {
            let recipe = |assignment: &Assignment| {
                let mut assignment = assignment.clone();
                assignment.output.clear();
                assignment.fps = 0;
                assignment
            };
            let shown = plan::running()
                .get("desk")
                .map(recipe)
                .or_else(|| assignments.values().next().map(recipe));
            let mut desk = Vec::new();
            let mut processes = Vec::new();
            for (name, assignment) in assignments {
                if Some(recipe(assignment)) == shown {
                    desk.push(name.clone());
                } else {
                    processes.push(PlannedProcess::Separate {
                        output: name.clone(),
                        reason: SeparateReason::RecipeDiffers,
                    });
                }
            }
            if !desk.is_empty() {
                processes.insert(
                    0,
                    PlannedProcess::Shared {
                        id: "desk".into(),
                        outputs: desk,
                    },
                );
            }
            TopologyPlan::from_iter(processes)
        },
    );
}

/// Review K1b-2 on the command path: "desk" runs A and B; `set-assignment`
/// changes A's recipe. The plan gets the recipe "desk" shows now (not the
/// desired one the command just saved), so A leaves for a process of its
/// own (Detach, make-before-break) and B stays: no restart of B, no event
/// for B.
#[test]
fn a_changed_recipe_of_a_leaves_and_b_stays() {
    running_recipe_planner();
    let mut fixture = running();
    let mut peer = hand_in(&mut fixture, "A");
    let before = root(&fixture.base.server);
    let mut next = fixture.base.assignment("C");
    next.output = "A".into();
    let server = &mut fixture.base.server;
    server.events = Default::default();
    run_accepted(server, apply_request(&[next], Some("A"), None))
        .expect("A's new wallpaper is accepted");
    assert_eq!(
        server.desired_edit().groups,
        [crate::manager_runtime::group_edit::GroupEntry {
            id: "desk".into(),
            members: vec!["B".into()],
        }],
        "B stays in desk, A leaves"
    );
    assert!(server.candidates.contains_key("A"), "A's own process");
    assert!(!member(server, "B").stop_requested);
    first_frame(server, &mut peer, "A");
    assert!(member(server, "A").stop_requested);
    assert!(!member(server, "B").stop_requested, "B is not touched");
    member_stopped(&mut fixture, "A");
    let server = &mut fixture.base.server;
    confirm(server, &mut peer, "A");
    assert_eq!(root(server), before, "B's process was restarted");
    assert_eq!(member(server, "B").stage, MemberStage::Active);
    assert_eq!(
        transactions(server),
        [("A".to_owned(), TransactionPhase::Committed)],
        "no event for B"
    );
}

/// Then `shared_processes` false: A, alone in "desk", gets a process of its
/// own and its one `transaction` event.
#[test]
fn shared_processes_off_gives_the_lone_output_its_own_process() {
    let mut fixture = b_leaves_by_command();
    let mut peer = hand_in(&mut fixture, "A");
    let server = &mut fixture.base.server;
    server.events = Default::default();
    server
        .commit_settings(
            &mut ControlConn::internal(),
            &json!({"manager":{"shared_processes":false}}),
        )
        .expect("accepted");
    assert!(server.desired_edit().groups.is_empty());
    assert!(server.candidates.contains_key("A"));
    first_frame(server, &mut peer, "A");
    member_stopped(&mut fixture, "A");
    let server = &mut fixture.base.server;
    confirm(server, &mut peer, "A");
    let a = process(server, "A");
    assert_eq!(a.kind, ProcessKind::Separate);
    assert_eq!(a.id.0, "output:A");
    assert_eq!(
        transactions(server),
        [("A".to_owned(), TransactionPhase::Committed)],
        "one event, for the output whose process changed"
    );
}

// Monitors that go away and come back (review F5b, decision
// `shared/merge-make-before-break`): a gone output keeps its process; only a
// change of intent moves it. Nothing is restarted, nothing owes an event,
// nothing requires recovery.

/// Every output with the same recipe (output and fps aside) as the first
/// one is in "desk", one alone too (the rest of a running process, as K1's
/// planner keeps it).
fn desk_for_all_planner() {
    plan::plan_with(
        |assignments: &std::collections::BTreeMap<String, Assignment>,
         _: Environment,
         _: &dyn Fn(&Assignment) -> bool| {
            let recipe = |assignment: &Assignment| {
                let mut assignment = assignment.clone();
                assignment.output.clear();
                assignment.fps = 0;
                assignment
            };
            let first = assignments.values().next().map(&recipe);
            let mut desk = Vec::new();
            let mut processes = Vec::new();
            for (name, assignment) in assignments {
                if Some(recipe(assignment)) == first {
                    desk.push(name.clone());
                } else {
                    processes.push(PlannedProcess::Separate {
                        output: name.clone(),
                        reason: SeparateReason::RecipeDiffers,
                    });
                }
            }
            if !desk.is_empty() {
                processes.insert(
                    0,
                    PlannedProcess::Shared {
                        id: "desk".into(),
                        outputs: desk,
                    },
                );
            }
            TopologyPlan::from_iter(processes)
        },
    );
}

/// What shows stays: the running generation of "desk" with these members.
fn running_shows(server: &Server, outputs: &[&str]) {
    let group = &server.groups["desk"];
    assert!(!group.stopping && !group.crashed && group.error.is_none());
    for output in outputs {
        let member = group
            .members
            .iter()
            .find(|member| member.expected.address.output == *output)
            .unwrap();
        assert!(!member.stop_requested, "{output} still shows");
    }
}

/// `apply` of A's unchanged assignment: a command that plans the topology
/// anew without changing anyone's intent.
fn replan_by_command(server: &mut Server) {
    let request = apply_request(std::slice::from_ref(&server.desired["A"]), Some("A"), None);
    run_accepted(server, request).expect("accepted");
}

/// Review F5b: "desk" runs A and B; B's monitor goes away, a command plans
/// the topology, B's monitor comes back, a command plans again. B stays in
/// "desk" throughout: the same root (generation and pid), no launch, no
/// member stop, no event for B, nothing requires recovery.
#[test]
fn a_monitor_gone_and_back_changes_nothing() {
    use crate::manager_runtime::group_runtime::transitions::seam as runtime;
    desk_for_all_planner();
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let before = root(server);
    server.events = Default::default();
    server.state.outputs.get_mut("B").unwrap().connection = crate::manager::Connection::Absent;
    replan_by_command(server);
    assert_eq!(
        server.desired_edit().group("desk").unwrap().members,
        ["A", "B"],
        "a gone output keeps its process"
    );
    running_shows(server, &["A", "B"]);
    server.state.outputs.get_mut("B").unwrap().connection = crate::manager::Connection::Present;
    replan_by_command(server);
    server.launch_owed(false).unwrap();
    assert_eq!(
        server.desired_edit().group("desk").unwrap().members,
        ["A", "B"]
    );
    running_shows(server, &["A", "B"]);
    assert_eq!(root(server), before, "the same root process");
    assert!(server.launches.is_empty(), "nothing launched");
    assert!(runtime::starts().is_empty(), "no candidate");
    assert!(
        !transactions(server).iter().any(|(output, _)| output == "B"),
        "no event for B: {:?}",
        transactions(server)
    );
    for output in ["A", "B"] {
        assert!(server.recovery_requirement(output).is_none());
    }
}

// Merge candidates and monitors (review F6, decision
// `shared/group-candidate-absent-output` for the candidate of a merge): a
// member whose output is gone or was never bound only waits for it; the
// outputs that show are not taken down for it.

/// A and B show their own processes, "a" {A, B} is planned with A's
/// wallpaper on both, and the candidate of "a" (a merge: no running
/// generation of "a") prepares next to them. `b` is B's connection.
fn merging(b: crate::manager::Connection, b_shows: bool) -> crate::manager_runtime::tests::Fixture {
    use crate::manager_runtime::group_edit::{Desired, GroupEntry};
    let mut base = crate::manager_runtime::tests::Fixture::new();
    let root = base.root.clone();
    base.server.recovery.test_capability(&root);
    let a = base.assignment("A");
    let mut b_next = a.clone();
    b_next.output = "B".into();
    let b_old = base.assignment("B");
    base.install(vec![a.clone(), b_old]);
    let server = &mut base.server;
    server.enabled = ["A", "B"].map(String::from).into();
    let mut next = Desired::from_parts(&server.desired, None);
    next.assignments.insert("B".into(), b_next.clone());
    next.groups = vec![GroupEntry {
        id: "a".into(),
        members: vec!["A".into(), "B".into()],
    }];
    server.set_desired(&next).unwrap();
    for (name, shows) in [("A", true), ("B", b_shows)] {
        let output = server.state.outputs.get_mut(name).unwrap();
        output.connection = if name == "B" {
            b
        } else {
            crate::manager::Connection::Present
        };
        output.running = shows;
        if !shows {
            output.confirmed = None;
        }
    }
    for (name, shows) in [("A", true), ("B", b_shows)] {
        if shows {
            let (worker, peer) = base.cpu_worker(name);
            std::mem::forget(peer); // An open control channel, like a live worker.
            base.server.active.insert(name.into(), worker);
        }
    }
    // The candidate of the merge, as `start_group_candidate` launches it
    // without a running generation: its own member tickets beside the
    // outputs' owners, its own held scope.
    let server = &mut base.server;
    let ticket = server.state.reserve_group_root().unwrap();
    let generation = GroupGeneration::new(ticket.request).unwrap();
    let specification = GroupSpecification {
        id: "a".into(),
        members: vec![a.clone(), b_next],
    };
    let members = specification
        .members
        .iter()
        .map(|assignment| {
            let member_ticket = server
                .state
                .begin_candidate(assignment.clone(), Instant::now())
                .unwrap();
            GroupMember {
                expected: ExpectedMember {
                    address: MemberAddress {
                        group: generation,
                        output: assignment.output.clone(),
                        ticket: member_ticket,
                    },
                    assignment: assignment.clone(),
                    current: None,
                    current_lane: None,
                    sent: None,
                    withdrawal: None,
                },
                stage: MemberStage::Waiting,
                committed: false,
                stop_requested: false,
                stop_nonce: None,
                historical_presents: 0,
                actual_confirmed: false,
                visual_receipt: None,
                contexts: std::collections::VecDeque::new(),
                deadline: None,
                activation: None,
                applied_interval: None,
                frame_stats: None,
                doubt: None,
            }
        })
        .collect();
    let mut owner = a;
    owner.output = "@shared:a".into();
    let (mut worker, peer) = base.cpu_worker("@shared:a");
    std::mem::forget(peer);
    worker.ticket = ticket;
    worker.stage = Stage::Preparing;
    base.server
        .recovery
        .test_hold_generation("@shared:a", ticket, &root);
    let candidate = GroupWorker {
        specification,
        owner,
        worker,
        members,
        profile: false,
        clock: None,
        endpoint: "synthetic".into(),
        audio_started: false,
        audio_permitted: false,
        source_clean: None,
        stopping: false,
        stop_command_pending: false,
        successor_deadline: None,
        error: None,
        crashed: false,
        dirty: false,
        terminal: TerminalObservations::default(),
        candidate_phase: Some(CandidatePhase::Preparing {
            deadline: Instant::now() + CANDIDATE_PREPARE_DEADLINE,
        }),
        replaces: None,
        fit: None,
    };
    base.server.group_candidates.insert("a".into(), candidate);
    base.server.launches.insert(Launch::Group("a".into()));
    base.server.events = Default::default();
    base
}

/// What the merge left: A shows its own process, the candidate of "a" goes
/// on, nobody gave way, nothing failed or requires recovery.
fn a_keeps_showing(server: &Server) {
    use crate::manager_runtime::group_runtime::transitions::seam as runtime;
    assert_eq!(
        server.active["A"].stage,
        Stage::Active,
        "A is not taken down for the merge"
    );
    assert!(
        runtime::retirements().is_empty(),
        "no break-before-make: {:?}",
        runtime::retirements()
    );
    let candidate = &server.group_candidates["a"];
    assert!(!candidate.stopping, "the candidate goes on");
    assert!(
        !transactions(server)
            .iter()
            .any(|(_, phase)| *phase == TransactionPhase::Failed),
        "nothing failed: {:?}",
        transactions(server)
    );
    for output in ["A", "B"] {
        assert!(server.recovery_requirement(output).is_none());
    }
}

/// The CPU fixture's own end does not stop a candidate root: its child is
/// stopped here by its own pidfd.
fn stop_candidate_roots(server: &mut Server) {
    for candidate in server.group_candidates.values_mut() {
        candidate.worker.owned.force_stop_for_test();
        let _ = candidate.worker.owned.try_wait();
    }
}

/// Review F6a: B's monitor goes away while the candidate of the merge
/// prepares. B only waits for it in the candidate; A, which shows, is not
/// taken down (before: the candidate gave way break-before-make and A went
/// dark for a merge that could not show anyway).
#[test]
fn merge_candidate_output_lost_while_preparing_does_not_blink() {
    let mut fixture = merging(crate::manager::Connection::Present, true);
    let server = &mut fixture.server;
    server.state.outputs.get_mut("B").unwrap().connection = crate::manager::Connection::Absent;
    server.poll_groups().expect("the candidate polls");
    a_keeps_showing(server);
    stop_candidate_roots(server);
}

/// Review F6b: B's monitor has shown nothing since the manager started
/// (`Unknown`, no process on it) and gets A's wallpaper. The merge is
/// make-before-break next to A: the candidate prepares on A, B's member
/// waits for its monitor; A is not taken down.
#[test]
fn merge_with_an_unbound_unknown_output_is_make_before_break() {
    let mut fixture = merging(crate::manager::Connection::Unknown, false);
    let server = &mut fixture.server;
    server.poll_groups().expect("the candidate polls");
    a_keeps_showing(server);
    stop_candidate_roots(server);
}
