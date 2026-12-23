//! Transition 2 of decision `shared/auto-topology`: an output leaves a
//! running Shared process for a process of its own, make-before-break; the
//! root and the other members are never restarted. The CPU fixture runs a
//! synthetic root; the output's own process is a CPU worker handed in
//! through the seam, driven by synthetic worker events.
use super::*;
use crate::manager_runtime::group_edit::GroupEntry;
use crate::manager_runtime::group_runtime::transitions::seam;
use crate::manager_runtime::topology::{
    PlannedProcess, TopologyAction, TopologyPlan, diff_topology,
};
use wlr_control::protocol::{Event, ProcessKind, SeparateReason, TransactionPhase};

/// Group "desk" (A, B) running a healthy generation, the group capability
/// granted.
pub(super) fn running() -> RuntimeFixture {
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let group = fixture.group.as_ref().unwrap();
    let specification = group.specification.clone();
    let owner = group.owner.clone();
    for member in &specification.members {
        fixture.base.server.state.cancel(&member.output);
    }
    let running = synthetic_restarted_group(&mut fixture, &specification, &owner);
    let server = &mut fixture.base.server;
    // The members committed their first frames: their outputs show them.
    for member in &specification.members {
        let output = server.state.outputs.get_mut(&member.output).unwrap();
        output.pending = None;
        output.confirmed = Some(member.clone());
        output.running = true;
        output.connection = crate::manager::Connection::Present;
    }
    server.groups.insert("desk".into(), running);
    server.recovery.test_capability(&root);
    fixture
}

fn shared(id: &str, outputs: &[&str]) -> PlannedProcess {
    PlannedProcess::Shared {
        id: id.into(),
        outputs: outputs.iter().map(|output| (*output).to_owned()).collect(),
    }
}

fn separate(output: &str, reason: SeparateReason) -> PlannedProcess {
    PlannedProcess::Separate {
        output: output.into(),
        reason,
    }
}

/// What runs now: "desk" over A and B.
fn current() -> TopologyPlan {
    TopologyPlan {
        processes: vec![shared("desk", &["A", "B"])],
    }
}

/// The K2 caller's side: the next assignments and the target plan's groups
/// in effect, then the diff carried out.
fn apply(
    fixture: &mut RuntimeFixture,
    assignments: &[Assignment],
    groups: Vec<GroupEntry>,
    target: &TopologyPlan,
) -> Vec<TopologyAction> {
    let server = &mut fixture.base.server;
    let mut next = server.desired_edit();
    for assignment in assignments {
        next.assignments
            .insert(assignment.output.clone(), assignment.clone());
    }
    next.groups = groups;
    server.set_desired(&next).unwrap();
    let actions = diff_topology(&current(), target);
    server.apply_topology(actions.clone()).unwrap();
    actions
}

/// Hands in the CPU worker the output's own process will be.
pub(super) fn hand_in(fixture: &mut RuntimeFixture, output: &str) -> UnixStream {
    let (worker, peer) = fixture.base.cpu_worker(output);
    seam::hand_in_output_candidate(worker);
    peer
}

/// (generation, pid) of the root of "desk".
pub(super) fn root(server: &Server) -> (u64, u32) {
    let group = &server.groups["desk"];
    (group.worker.ticket.request, group.worker.owned.id())
}

pub(super) fn member<'group>(server: &'group Server, output: &str) -> &'group GroupMember {
    server.groups["desk"]
        .members
        .iter()
        .find(|member| member.expected.address.output == output)
        .unwrap()
}

/// The member on `output` shows on its bound surface (the fixture's
/// members start unbound, which status reports as disconnected).
pub(super) fn bind(server: &mut Server, output: &str) {
    let member = server
        .groups
        .get_mut("desk")
        .unwrap()
        .members
        .iter_mut()
        .find(|member| member.expected.address.output == output)
        .unwrap();
    member.expected.current = Some(FrameContext {
        binding: binding(1),
        sequence: 1,
        confirmation: 1,
    });
}

/// Lets the manager advance the candidate on `output` once.
pub(super) fn advance_candidate(server: &mut Server, output: &str) {
    let mut worker = server.candidates.remove(output).unwrap();
    server.advance(output, &mut worker).unwrap();
    server.candidates.insert(output.into(), worker);
}

/// The candidate on `output` configures, prepares and shows its first frame.
pub(super) fn first_frame(server: &mut Server, peer: &mut UnixStream, output: &str) {
    let request = server.candidates[output].ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1}),
    ] {
        send(peer, &event).unwrap();
    }
    advance_candidate(server, output);
}

/// The root reports the (unbound) member on `output` stopped.
pub(super) fn member_stopped(fixture: &mut RuntimeFixture, output: &str) {
    let server = &fixture.base.server;
    let address = member(server, output).expected.address.clone();
    let request = server.groups["desk"].worker.ticket.request;
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member-unbound-cancelled","request":request,"output":output,
            "member_request":address.ticket.request,"member_connection":address.ticket.connection}),
    )
    .unwrap();
    fixture.base.server.poll_groups().unwrap();
}

/// The candidate on `output` confirms its frame and becomes the output's
/// process.
pub(super) fn confirm(server: &mut Server, peer: &mut UnixStream, output: &str) {
    advance_candidate(server, output);
    assert_eq!(server.candidates[output].stage, Stage::Confirming);
    let request = server.candidates[output].ticket.request;
    send(
        peer,
        &json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
    )
    .unwrap();
    advance_candidate(server, output);
    assert_eq!(server.candidates[output].stage, Stage::Active);
}

pub(super) fn process(server: &Server, output: &str) -> wlr_control::protocol::ProcessStatus {
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    status
        .outputs
        .into_iter()
        .find(|entry| entry.name == output)
        .and_then(|entry| entry.process)
        .unwrap()
}

/// B leaves "desk" for `next`; A stays in "desk" as a runtime group of one.
/// Returns the fixture after B's own process took over.
fn b_leaves(next: impl FnOnce(&RuntimeFixture) -> Assignment) -> RuntimeFixture {
    let mut fixture = running();
    let next = next(&fixture);
    let mut peer = hand_in(&mut fixture, "B");
    let before = root(&fixture.base.server);
    let target = TopologyPlan {
        processes: vec![
            shared("desk", &["A"]),
            separate("B", SeparateReason::RecipeDiffers),
        ],
    };
    let actions = apply(
        &mut fixture,
        std::slice::from_ref(&next),
        vec![GroupEntry {
            id: "desk".into(),
            members: vec!["A".into()],
        }],
        &target,
    );
    assert!(
        actions.contains(&TopologyAction::Detach {
            process: "desk".into(),
            output: "B".into(),
        }),
        "{actions:?}"
    );
    let server = &mut fixture.base.server;
    // Make-before-break: B's own process prepares, its member still shows.
    assert!(server.candidates.contains_key("B"));
    assert!(!member(server, "B").stop_requested);
    first_frame(server, &mut peer, "B");
    // B's own process shows: now its member detaches, A's does not.
    assert_eq!(server.candidates["B"].stage, Stage::RetiringOld);
    assert!(member(server, "B").stop_requested);
    assert!(!member(server, "A").stop_requested);
    member_stopped(&mut fixture, "B");
    let server = &mut fixture.base.server;
    assert_eq!(member(server, "B").stage, MemberStage::CancelledUnbound);
    confirm(server, &mut peer, "B");
    // A was never restarted: the same root generation and process.
    assert_eq!(root(server), before, "A's process was restarted");
    let group = &server.groups["desk"];
    assert!(!group.stopping && group.worker.exit.is_none());
    assert_eq!(member(server, "A").stage, MemberStage::Active);
    assert!(!member(server, "A").stop_requested);
    assert_eq!(
        server.state.outputs["B"].confirmed.as_ref(),
        Some(&next),
        "B committed its own assignment"
    );
    // A alone in "desk" is a process of its own for the user, with the id
    // it had: nothing changed for A.
    bind(server, "A");
    let a = process(server, "A");
    assert_eq!(a.kind, ProcessKind::Separate);
    assert_eq!(a.id.0, "shared:desk");
    assert!(a.peers.is_empty());
    let b = process(server, "B");
    assert_eq!(b.kind, ProcessKind::Separate);
    assert_eq!(b.id.0, "output:B");
    fixture
}

#[test]
fn b_with_another_wallpaper_leaves_the_shared_process_and_a_is_not_restarted() {
    b_leaves(|fixture| {
        let mut next = fixture.base.assignment("B");
        next.fps = 24;
        next
    });
}

/// Without a display B's own process cannot start next to its member, which
/// shows nothing either: the member leaves, and the owed launch is carried
/// out once a display answers.
#[test]
fn an_output_leaving_the_shared_process_waits_for_a_display() {
    use wlr_platform::WatchedOutputs;
    leaves_without_a_display(WatchedOutputs::CompositorLost, |server| {
        crate::manager_runtime::output_registry::server_tests::played::report(
            server,
            WatchedOutputs::Connected(Vec::new()),
        );
    });
}

/// After the end of the session the launch waits for the next command.
#[test]
fn an_output_leaving_the_shared_process_after_the_session_waits_for_a_command() {
    use crate::manager_runtime::output_registry::server_tests::played::display_answers;
    use wlr_platform::{OutputsSnapshot, WatchedOutputs};
    leaves_without_a_display(WatchedOutputs::SessionOver, |server| {
        display_answers(server, OutputsSnapshot::default());
        server.owe_transactions(&["B".to_owned()].into());
        server.reach_display();
    });
}

/// B leaves "desk" while the display is `gone`; `back` brings one.
fn leaves_without_a_display(gone: wlr_platform::WatchedOutputs, back: impl FnOnce(&mut Server)) {
    let report = crate::manager_runtime::output_registry::server_tests::played::report;

    let mut fixture = running();
    let mut next = fixture.base.assignment("B");
    next.fps = 24;
    let _peer = hand_in(&mut fixture, "B");
    report(&mut fixture.base.server, gone);
    let target = TopologyPlan {
        processes: vec![
            shared("desk", &["A"]),
            separate("B", SeparateReason::RecipeDiffers),
        ],
    };
    let groups = vec![GroupEntry {
        id: "desk".into(),
        members: vec!["A".into()],
    }];
    apply(&mut fixture, &[next], groups, &target);
    let server = &mut fixture.base.server;
    server.launch_owed(false).unwrap();
    assert!(!server.candidates.contains_key("B"));
    assert!(server.state.outputs["B"].pending.is_none());
    assert!(server.launch_owed_for("B"));
    assert!(member(server, "B").stop_requested);
    member_stopped(&mut fixture, "B");
    let server = &mut fixture.base.server;
    server.launch_owed(false).unwrap();
    assert!(server.launch_owed_for("B"));

    back(server);
    server.launch_owed(false).unwrap();
    assert!(server.candidates.contains_key("B"));
    assert!(!server.launch_owed_for("B"));
}

#[test]
fn a_property_committed_on_b_alone_moves_b_to_its_own_process() {
    b_leaves(|fixture| {
        let mut next = fixture.base.server.desired["B"].clone();
        next.properties.insert(
            "glow".into(),
            serde_json::from_value(json!({"type":"number","value":2.0})).unwrap(),
        );
        next
    });
}

#[test]
fn shared_processes_off_moves_every_output_to_its_own_process_with_an_event_each() {
    let mut fixture = running();
    let mut peers = [hand_in(&mut fixture, "A"), hand_in(&mut fixture, "B")];
    let server = &mut fixture.base.server;
    let mut settings = server.desktop.manager();
    settings.shared_processes = false;
    server.persist_with_manager(settings, true).unwrap();
    let accepted = server.revision;
    // Both enabled outputs change process. Register the debt after saving,
    // before applying the topology, as commit_settings does.
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.events = Default::default();
    let target = TopologyPlan {
        processes: vec![
            separate("A", SeparateReason::Disabled),
            separate("B", SeparateReason::Disabled),
        ],
    };
    let actions = apply(&mut fixture, &[], Vec::new(), &target);
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, TopologyAction::Retire(_))),
        "the root retires by itself once its last member left: {actions:?}"
    );
    for (output, peer) in ["A", "B"].into_iter().zip(&mut peers) {
        let server = &mut fixture.base.server;
        assert!(server.groups.contains_key("desk"), "nothing went dark");
        first_frame(server, peer, output);
        member_stopped(&mut fixture, output);
        confirm(&mut fixture.base.server, peer, output);
    }
    let server = &fixture.base.server;
    for output in ["A", "B"] {
        assert_eq!(process(server, output).id.0, format!("output:{output}"));
        assert!(
            server.events.iter().any(|event| matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Committed,
                    output: name,
                    revision,
                    ..
                } if name == output && *revision == accepted
            )),
            "no committed for {output}: {:?}",
            server.events
        );
    }
    // Every member left: the root retires by itself.
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested)
    );
}

#[test]
fn a_runtime_group_of_one_is_a_valid_plan_group() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let mut next = server.desired_edit();
    next.groups = vec![GroupEntry {
        id: "desk".into(),
        members: vec!["A".into()],
    }];
    server.set_desired(&next).unwrap();
    assert_eq!(server.desired_group_of("A").as_deref(), Some("desk"));
    assert_eq!(server.desired_group_of("B"), None);
}

#[test]
fn a_detach_the_plan_still_groups_is_refused_without_touching_the_member() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let error = server
        .apply_topology(vec![TopologyAction::Detach {
            process: "desk".into(),
            output: "B".into(),
        }])
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("keeps it in one"),
        "{error:#}"
    );
    assert!(!member(server, "B").stop_requested);
    assert!(server.candidates.is_empty());
}

/// Running generation of "desk" over A, B and C, members committed.
fn running_three() -> RuntimeFixture {
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let group = fixture.group.as_ref().unwrap();
    let mut specification = group.specification.clone();
    let owner = group.owner.clone();
    let mut c = specification.members[0].clone();
    c.output = "C".into();
    specification.members.push(c.clone());
    let server = &mut fixture.base.server;
    let mut next = server.desired_edit();
    next.assignments.insert("C".into(), c);
    next.groups[0].members.push("C".into());
    server.set_desired(&next).unwrap();
    server.enabled.insert("C".into());
    server.persist(None, true).unwrap();
    for name in ["A", "B"] {
        server.state.cancel(name);
    }
    let running = synthetic_restarted_group(&mut fixture, &specification, &owner);
    let server = &mut fixture.base.server;
    for member in &specification.members {
        let output = server.state.outputs.get_mut(&member.output).unwrap();
        output.pending = None;
        output.confirmed = Some(member.clone());
        output.running = true;
    }
    server.groups.insert("desk".into(), running);
    server.recovery.test_capability(&root);
    fixture
}

/// An output leaves without a process of its own (switched off, its
/// assignment removed, forgotten): its member detaches, the others keep
/// running in the same root; the last member leaving retires the root.
#[test]
fn a_switched_off_output_goes_dark_and_the_others_are_not_restarted() {
    let mut fixture = running_three();
    let server = &mut fixture.base.server;
    let before = root(server);
    server.enabled.remove("C");
    let mut next = server.desired_edit();
    next.groups[0].members = vec!["A".into(), "B".into()];
    server.set_desired(&next).unwrap();
    let current = TopologyPlan {
        processes: vec![shared("desk", &["A", "B", "C"])],
    };
    let target = TopologyPlan {
        processes: vec![shared("desk", &["A", "B"])],
    };
    let actions = diff_topology(&current, &target);
    assert!(
        actions.contains(&TopologyAction::Release {
            process: "desk".into(),
            output: "C".into(),
        }),
        "{actions:?}"
    );
    server.apply_topology(actions).unwrap();
    assert!(member(server, "C").stop_requested);
    // Already leaving: nothing more is sent.
    assert!(!server.release_group_member("desk", "C").unwrap());
    // Not a member of that process.
    assert!(!server.release_group_member("other", "A").unwrap());
    member_stopped(&mut fixture, "C");
    let server = &fixture.base.server;
    assert_eq!(member(server, "C").stage, MemberStage::CancelledUnbound);
    assert!(!server.output_held_by_group("C"), "C is dark");
    assert!(!server.state.outputs["C"].running);
    assert!(server.candidates.is_empty() && server.launches.is_empty());
    assert_eq!(root(server), before, "A and B were restarted");
    assert!(!server.groups["desk"].stopping);
    for output in ["A", "B"] {
        assert!(!member(server, output).stop_requested, "{output}");
        assert_eq!(member(server, output).stage, MemberStage::Active);
    }
    // The last two leave: the root retires by itself.
    for output in ["A", "B"] {
        assert!(
            fixture
                .base
                .server
                .release_group_member("desk", output)
                .unwrap()
        );
        member_stopped(&mut fixture, output);
    }
    let server = &fixture.base.server;
    assert!(
        server.groups.get("desk").is_none_or(|group| group.stopping),
        "the root of a process without members still runs"
    );
}
