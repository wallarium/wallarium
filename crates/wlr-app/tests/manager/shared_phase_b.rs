//! Phase B (decisions `groups/typed-refusal-codes-with-hints`, `groups/running-change-internal-action`, `groups/live-applied-settings`, `groups/fps-lowering-member-display-limit`, `groups/property-commands-target-group`, `groups/apply-with-groups-merges-saved`, `groups/desired-sole-assignment-source`, `groups/removed-member-releases-own-output`, `groups/root-receives-own-group-only`, `groups/multiple-groups-alongside-independent`, `groups/status-transition-reconfiguring`, `groups/deferred-start-error`, `groups/sound-error-during-stop-not-failure`, `groups/new-output-beside-group-is-addition`, `audio/script-disabled-layer-starts-silent`): a running group changes without a stop by the
//! user — live, member detach, or a rebuild inside the manager — and runs next
//! to independent outputs. The CPU fixture runs synthetic group roots; a new
//! generation's launch stops at the kernel admission, after the intent.
use super::*;
use crate::manager_runtime::control::ControlConn;
use crate::manager_runtime::group_runtime::Launch;
use crate::manager_runtime::group_runtime::transitions::seam;
use wlr_control::protocol::{ErrorCode, Transition};

/// The restart fixture with its healthy generation running and the group
/// capability granted, so commands get past the pre-offer checks.
fn running() -> RuntimeFixture {
    running_with_fps(None)
}

fn running_with_fps(fps: Option<u32>) -> RuntimeFixture {
    running_with_generation(fps, synthetic_restarted_group)
}

fn running_with_generation(
    fps: Option<u32>,
    start: impl FnOnce(&mut RuntimeFixture, &GroupSpecification, &Assignment) -> GroupWorker,
) -> RuntimeFixture {
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let group = fixture.group.as_ref().unwrap();
    let mut specification = group.specification.clone();
    let mut owner = group.owner.clone();
    // The fixture's first generation never ran: release its member tickets.
    for member in &specification.members {
        fixture.base.server.state.cancel(&member.output);
    }
    if let Some(fps) = fps {
        let server = &mut fixture.base.server;
        let mut desired = server.desired_edit();
        for member in &mut specification.members {
            member.fps = fps;
            desired.assignments.get_mut(&member.output).unwrap().fps = fps;
        }
        owner.fps = fps;
        server.set_desired(&desired).unwrap();
        server.persist(None, true).unwrap();
    }
    let running = start(&mut fixture, &specification, &owner);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), running);
    server.recovery.test_capability(&root);
    fixture
}

/// Apply the assignments of every member of the current Shared process.
fn change(server: &mut Server, edit: impl Fn(&mut Value)) -> Result<()> {
    let revision = server.revision;
    let result = change_members(server, edit);
    assert!(
        server.revision > revision,
        "the change was accepted: {result:?}"
    );
    result
}

fn generation(server: &Server) -> u64 {
    server.groups["desk"].worker.ticket.request
}

fn status(server: &Server) -> wlr_control::protocol::Status {
    server.wire_status(&mut super::super::control::WireCache::default())
}

#[test]
fn unchanged_apply_of_a_running_group_changes_nothing() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let before = generation(server);
    change(server, |_| {}).expect("an unchanged group needs no launch");
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, before);
    assert!(!group.stopping && group.members.iter().all(|m| !m.stop_requested));
    assert!(server.launches().is_empty());
    assert!(
        status(server)
            .outputs
            .iter()
            .all(|output| output.transition.is_none())
    );
}

#[test]
fn power_and_a_lower_cap_fps_go_live_without_a_new_generation() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let before = generation(server);
    change(server, |assignment| {
        if assignment["output"] == "A" {
            assignment["fps"] = json!(10);
            assignment["power"] = json!({"occluded":{"mode":"pause"}});
        }
    })
    .expect("live change needs no launch");
    assert_eq!(generation(server), before, "no new generation");
    assert!(!server.groups["desk"].stopping);
    assert!(server.launches().is_empty());
    assert_eq!(server.desired["A"].fps, 10, "saved");
    // The lower fps reaches member A as its presentation cap.
    let (members, _) = server.groups["desk"]
        .desktop_targets(&server.desktop, &server.desired)
        .unwrap();
    assert_eq!(members["A"]["cap"], 10, "{members}");
    assert_eq!(members["B"]["cap"], Value::Null, "{members}");
}

/// The `transaction` events queued for subscribers.
fn transactions(server: &Server) -> Vec<wlr_control::protocol::Event> {
    server
        .events
        .iter()
        .filter(|event| matches!(event, wlr_control::protocol::Event::Transaction { .. }))
        .cloned()
        .collect()
}

/// Decision `protocol/transaction-terminal-event`: an accepted change a
/// running group takes live (no new generation) still ends in exactly one
/// `transaction` `committed` per member output, with the accepted revision.
/// Before, only a first frame sent `committed`, and the GUI waited forever.
#[test]
fn a_live_group_change_ends_in_one_committed() {
    use wlr_control::protocol::{Applied, Event, TransactionPhase};
    let mut fixture = running();
    let server = &mut fixture.base.server;
    server.events = Default::default();
    change(server, |assignment| {
        assignment["power"] = json!({"occluded":{"mode":"pause"}});
    })
    .expect("live change needs no launch");
    let accepted = server.revision;
    let events = transactions(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Committed,
                revision,
                message: None,
                code: None,
                applied: Some(Applied::Live),
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
}

/// не запускался: решение «без сборок» 2026-11-23
#[test]
fn lowering_cap_fps_ends_in_one_live_commit_per_group_output() {
    use wlr_control::protocol::{Applied, Event, TransactionPhase};
    let mut fixture = running_with_fps(Some(60));
    let server = &mut fixture.base.server;
    let before = generation(server);
    let pid = server.groups["desk"].worker.owned.id();
    server.events = Default::default();
    change(server, |assignment| assignment["fps"] = json!(30))
        .expect("lowering a presentation cap needs no launch");

    assert_eq!(generation(server), before, "the generation stays");
    let group = &server.groups["desk"];
    assert_eq!(group.worker.owned.id(), pid, "the root stays");
    assert!(server.launches().is_empty(), "{:?}", server.launches());
    assert!(server.group_candidates.is_empty());
    for member in &group.members {
        let launched = &member.expected.assignment;
        assert_eq!(launched.fps, 60, "the launch cap stays");
        assert_eq!(launched.fps_mode, wlr_platform::FpsMode::Cap);
        let effective = &server.desired[&launched.output];
        assert_eq!(effective.fps, 30);
        assert!(server.group_member_shows(&launched.output, effective));
        assert!(!server.group_member_shows(&launched.output, launched));
    }
    let accepted = server.revision;
    let events = transactions(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Committed,
                revision,
                applied: Some(Applied::Live),
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
    server.settle_transactions();
    assert_eq!(
        transactions(server).len(),
        events.len(),
        "no duplicate commit"
    );
}

/// Decision `protocol/transaction-terminal-event`: an accepted apply that
/// changes nothing of a running group bumps the revision and ends in one
/// `committed` too.
#[test]
fn an_unchanged_group_apply_ends_in_one_committed() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = running();
    let server = &mut fixture.base.server;
    server.events = Default::default();
    change(server, |_| {}).expect("an unchanged group needs no launch");
    let accepted = server.revision;
    let events = transactions(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Committed,
                revision,
                applied: Some(wlr_control::protocol::Applied::Live),
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
}

/// Decision `protocol/transaction-terminal-event`: a change that needs a new
/// generation sends nothing at accept; the group owes the accepted revision
/// to the new generation's first frame (or to its failure).
#[test]
fn a_relaunching_group_change_owes_its_event_to_the_first_frame() {
    seam::assume_candidate_starts(true);
    let mut fixture = running();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    server.events = Default::default();
    // The candidate's launch stops at the CPU kernel admission or waits.
    let _ = change(server, |assignment| {
        assignment["project"] = json!(other);
    });
    let accepted = server.revision;
    assert!(
        transactions(server).is_empty(),
        "{:?}",
        transactions(server)
    );
    server.settle_transactions();
    assert!(transactions(server).is_empty(), "nothing shown yet");
    assert_eq!(server.rejections.owed("A"), Some(accepted));
    assert_eq!(server.rejections.owed("B"), Some(accepted));
}

fn set_fps(server: &mut Server, output: &str, fps: u32) -> u64 {
    use wlr_control::protocol::{Reply, ServerFrame};

    let mut assignment = server.desired[output].clone();
    assignment.fps = fps;
    let wire = assignment.to_wire();
    let request = Request::set_assignment(wire).unwrap();
    let reply = run_accepted(server, request).expect("accepted set-assignment");
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted set-assignment, got {reply:?}");
    };
    revision
}

/// Every tuple describes one terminal event. Sorting leaves any duplicates visible.
fn failed_transactions(server: &Server) -> Vec<(String, u64, wlr_control::protocol::RejectedCode)> {
    use wlr_control::protocol::{Event, TransactionPhase};

    let mut failures: Vec<_> = transactions(server)
        .into_iter()
        .map(|event| match event {
            Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code: Some(code),
                applied: None,
                ..
            } => (output, revision, code),
            other => panic!("expected a failed transaction, got {other:?}"),
        })
        .collect();
    failures.sort_by(|left, right| (&left.0, left.1).cmp(&(&right.0, right.1)));
    failures
}

#[test]
fn raising_one_members_cap_owes_both_outputs_a_new_generation() {
    use wlr_control::protocol::{ProblemCode, RejectedCode};

    super::transaction_per_output::desk_planner();
    for with_prior_debt in [false, true] {
        let mut fixture = running_with_fps(Some(30));
        fixture.base.low_memory();
        let server = &mut fixture.base.server;
        server.events = Default::default();
        let prior = with_prior_debt.then(|| {
            wait_for_output(server, "B");
            let revision = set_fps(server, "B", 30);
            assert_eq!(server.rejections.owed("B"), Some(revision));
            revision
        });
        assert!(transactions(server).is_empty());

        let before = server.revision;
        let accepted = set_fps(server, "A", 60);
        assert!(accepted > before);
        assert_eq!(planned_group(server, &["A", "B"]), "desk");
        assert!(server.launches().contains(&Launch::Group("desk".into())));
        assert_eq!(server.desired["B"].fps, 30);
        server.settle_transactions();
        assert_eq!(server.rejections.owed("A"), Some(accepted));
        assert_eq!(server.rejections.owed("B"), Some(accepted));
        let superseded = prior.map(|revision| ("B".to_owned(), revision, RejectedCode::Superseded));
        assert_eq!(failed_transactions(server), superseded.as_slice());

        // Both held CPU scopes become extinct. The owed generation can now
        // reach kernel admission, where the fixture refuses it.
        let mut retired = server.groups.remove("desk").unwrap();
        let mut first = fixture.group.take().unwrap();
        for group in [&mut retired, &mut first] {
            kill_root(group);
            server
                .test_extinguish(RESTART_KEY, group.worker.ticket.request, Instant::now())
                .unwrap();
        }
        server.launch_owed(false).unwrap();
        assert!(server.launches().is_empty());
        assert!(server.last_error.is_none());
        assert!(server.groups.is_empty() && server.group_candidates.is_empty());
        server.settle_transactions();
        for name in ["A", "B"] {
            assert_eq!(server.rejections.owed(name), None, "{name} settled");
            assert_eq!(
                server.state.outputs[name]
                    .last_failure
                    .as_ref()
                    .map(|problem| &problem.code),
                Some(&ProblemCode::LaunchFailed),
                "{name} records the failed launch"
            );
        }
        let mut expected = vec![("A".to_owned(), accepted, RejectedCode::ActivationFailed)];
        expected.extend(superseded);
        expected.push(("B".to_owned(), accepted, RejectedCode::ActivationFailed));
        assert_eq!(failed_transactions(server), expected);
    }
}

#[test]
fn an_old_members_first_frame_does_not_settle_the_replacement() {
    use wlr_control::protocol::Event;

    super::transaction_per_output::desk_planner();
    let mut fixture = running_with_generation(Some(30), restarting_group);
    // Give A its first frame. Leave B bound and preparing in the same root.
    let first = std::mem::replace(
        &mut fixture.group,
        fixture.base.server.groups.remove("desk"),
    )
    .unwrap();
    fixture.activate_first();
    fixture.bind_and_prepare(1);
    fixture.advance().unwrap();
    let activate = super::super::receive(&mut fixture.peer, MAX_BYTES).unwrap();
    assert_eq!(activate["command"], "shared-member");
    let running = fixture.group.replace(first).unwrap();
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), running);
    assert!(server.group_member_shows("A", &server.desired["A"]));
    assert_eq!(
        server.groups["desk"].members[1].stage,
        MemberStage::Submitted
    );

    let accepted = set_fps(server, "A", 60);
    assert_eq!(server.rejections.owed("B"), Some(accepted));
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    assert!(server.group_candidates.is_empty(), "the launch waits for B");

    let first = std::mem::replace(
        &mut fixture.group,
        fixture.base.server.groups.remove("desk"),
    )
    .unwrap();
    fixture.present(1, 0).unwrap();
    fixture.advance().unwrap();
    let confirm = super::super::receive(&mut fixture.peer, MAX_BYTES).unwrap();
    assert_eq!(confirm["command"], "shared-member");
    fixture.present(1, 1).unwrap();
    fixture.advance().unwrap();
    let running = fixture.group.replace(first).unwrap();
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), running);
    assert!(server.group_member_shows("B", &server.desired["B"]));
    server.settle_transactions();
    assert_eq!(server.rejections.owed("B"), Some(accepted));
    assert!(!transactions(server).iter().any(|event| matches!(
        event,
        Event::Transaction { output, revision, .. } if output == "B" && *revision == accepted
    )));
}

/// The first Shared process prepares next to the processes its outputs show:
/// no group runs yet, and the service stops as next to any other candidate
/// (decision `manager/quiesce-waits-for-output`).
#[test]
fn a_merge_candidate_next_to_independent_outputs_does_not_refuse_quiesce() {
    let (mut fixture, _peers) = merge_candidate();
    let server = &mut fixture.server;
    assert!(server.shared_quiesce());
    assert!(server.shared_quiesce_state().unwrap().is_some());

    // A generation nobody accounts for still refuses.
    let ticket = server.state.reserve_group_root().unwrap();
    server
        .recovery
        .test_hold_generation("@shared:other", ticket, &fixture.root);
    assert!(server.shared_quiesce_state().is_err());
}

/// The process on output `index` of [`merge_candidate`] reports that its
/// monitor is unplugged.
fn unplug(server: &mut Server, peers: &mut [UnixStream], index: usize) {
    let name = ["A", "B"][index];
    let request = server.active[name].ticket.request;
    super::super::send(
        &mut peers[index],
        &json!({"event":"waiting-for-output","request":request,"preflight":"monitor unplugged"}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.active[name].stage, Stage::Waiting);
}

/// B's monitor goes away while the first Shared process prepares: its member
/// there never had the output and reports nothing, B's own process does. The
/// candidate goes on for A alone.
#[test]
fn a_monitor_unplugged_under_its_process_is_absent_for_the_merge_candidate() {
    let (mut fixture, mut peers) = merge_candidate();
    let server = &mut fixture.server;
    assert!(server.group_output_present("desk", "B"));
    unplug(server, &mut peers, 1);
    assert!(!server.group_output_present("desk", "B"));
    assert!(server.group_output_present("desk", "A"));
    let output = &server.state.outputs["B"];
    assert!(output.candidate.as_ref().unwrap().awaits_output());
    assert!(!server.group_candidates["desk"].stopping);
}

/// Every monitor goes away while the first Shared process prepares: the
/// candidate leaves, no group ever ran, and the owed launch waits for a
/// monitor next to the two waiting processes. The service stops meanwhile.
#[test]
fn a_merge_whose_monitors_all_went_away_does_not_refuse_quiesce() {
    let (mut fixture, mut peers) = merge_candidate();
    let server = &mut fixture.server;
    unplug(server, &mut peers, 0);
    unplug(server, &mut peers, 1);
    server.poll().unwrap();
    let candidate = &server.group_candidates["desk"];
    assert!(candidate.stopping);
    let request = candidate.worker.ticket.request;
    for receipt in [
        json!({"event":"shared-source-retired","request":request,"clean":true}),
        json!({"event":"retired","request":request,"clean":true,"ok":true,"error":null}),
    ] {
        super::super::send(&mut peers[2], &receipt).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.group_candidates.is_empty()
        || server
            .recovery
            .group_generations(RESTART_KEY)
            .next()
            .is_some()
    {
        assert!(
            Instant::now() < deadline,
            "the candidate did not retire: {:?} {:?}",
            server
                .recovery
                .group_generations(RESTART_KEY)
                .collect::<Vec<_>>(),
            server.audio.keys().collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(5));
        server.poll().unwrap();
    }
    server.poll().unwrap();
    assert!(server.groups.is_empty());
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    assert!(server.shared_quiesce());
    assert!(server.shared_quiesce_state().unwrap().is_some());
}

/// A and B show one wallpaper from their own processes; the candidate of
/// the Shared process "desk" prepares next to them.
fn merge_candidate() -> (crate::manager_runtime::tests::Fixture, Vec<UnixStream>) {
    use crate::manager::Connection;
    use crate::manager_runtime::tests::Fixture;

    super::transaction_per_output::desk_planner();
    let mut fixture = Fixture::new();
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    let mut a = fixture.scene_assignment("A");
    a.fps = 30;
    let b = Assignment {
        output: "B".into(),
        ..a.clone()
    };
    fixture.install(vec![a, b]);
    let mut peers: Vec<_> = ["A", "B"]
        .into_iter()
        .map(|name| {
            let (mut worker, peer) = fixture.cpu_worker(name);
            let server = &mut fixture.server;
            worker.ticket = server.state.reserve_group_root().unwrap();
            server.active.insert(name.to_owned(), worker);
            server.enabled.insert(name.to_owned());
            let output = server.state.outputs.get_mut(name).unwrap();
            output.connection = Connection::Present;
            output.running = true;
            peer
        })
        .collect();
    let (root, candidate_peer) = fixture.cpu_worker(RESTART_KEY);
    peers.push(candidate_peer);
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    seam::hand_in_group_root(root, scopes);

    let server = &mut fixture.server;
    server.recovery.test_capability(&fixture.root);
    server
        .commit_settings(
            &mut ControlConn::internal(),
            &json!({"manager":{"shared_processes":true}}),
        )
        .unwrap();
    assert_eq!(planned_group(server, &["A", "B"]), "desk");
    assert!(server.groups.is_empty());
    let candidate = &server.group_candidates["desk"];
    assert_eq!(candidate.replaces, None);
    (fixture, peers)
}

#[test]
fn replacing_a_merge_candidate_owes_the_unchanged_member() {
    use wlr_control::protocol::RejectedCode;

    let (mut fixture, _peers) = merge_candidate();
    let server = &mut fixture.server;
    let prior = server.rejections.owed("B").expect("the merge owes B");
    assert!(transactions(server).is_empty());
    let accepted = set_fps(server, "A", 60);
    assert!(server.group_candidates["desk"].stopping);
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    assert_eq!(server.rejections.owed("B"), Some(accepted));
    assert!(prior < accepted);
    assert_eq!(
        failed_transactions(server),
        [
            ("A".to_owned(), prior, RejectedCode::Superseded),
            ("B".to_owned(), prior, RejectedCode::Superseded),
        ]
    );
}

#[test]
fn keeping_the_preparing_generation_keeps_the_unchanged_members_debt() {
    use wlr_control::protocol::RejectedCode;

    super::transaction_per_output::desk_planner();
    let mut fixture = running_with_fps(Some(30));
    // Release the fixture's unused first root. Candidate admission requires
    // exactly one held generation next to the new candidate.
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    fixture
        .base
        .server
        .recovery
        .test_forget_generation(first.worker.ticket.request);
    let (root, _candidate_peer) = fixture.base.cpu_worker(RESTART_KEY);
    let scopes = fixture.base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    seam::hand_in_group_root(root, scopes);

    let server = &mut fixture.base.server;
    let running = generation(server);
    let prior = set_fps(server, "A", 60);
    let candidate = &server.group_candidates["desk"];
    assert_eq!(candidate.replaces, Some(running));
    let ticket = candidate.worker.ticket;
    assert_eq!(server.rejections.owed("B"), Some(prior));
    assert!(transactions(server).is_empty());

    let accepted = set_fps(server, "A", 60);
    assert!(accepted > prior);
    assert_eq!(generation(server), running);
    assert_eq!(server.group_candidates["desk"].worker.ticket, ticket);
    assert!(!server.group_candidates["desk"].stopping);
    assert_eq!(server.rejections.owed("A"), Some(accepted));
    assert_eq!(server.rejections.owed("B"), Some(prior));
    assert_eq!(
        failed_transactions(server),
        [("A".to_owned(), prior, RejectedCode::Superseded)]
    );
}

#[test]
fn lowering_one_members_cap_commits_only_that_output_live() {
    use wlr_control::protocol::{Applied, Event, TransactionPhase};

    super::transaction_per_output::desk_planner();
    let mut fixture = running_with_fps(Some(30));
    let server = &mut fixture.base.server;
    let before = generation(server);
    let revision_before = server.revision;
    server.events = Default::default();

    let accepted = set_fps(server, "A", 10);
    assert!(accepted > revision_before);
    assert_eq!(generation(server), before);
    assert!(server.launches().is_empty());
    assert_eq!(server.desired["A"].fps, 10);
    assert_eq!(server.desired["B"].fps, 30);
    assert_eq!(server.rejections.owed("A"), None, "settled live");
    assert_eq!(server.rejections.owed("B"), None);
    let events = transactions(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Committed,
                revision,
                code: None,
                applied: Some(Applied::Live),
                ..
            }] if output == "A" && *revision == accepted
        ),
        "{events:?}"
    );
}

#[test]
fn another_wallpaper_rebuilds_the_running_group_inside_the_manager() {
    // The break-before-make path (decision `shared/group-make-before-break`).
    let mut fixture = running();
    fixture.base.low_memory();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    let before = generation(server);
    change(server, |assignment| {
        assignment["project"] = json!(other);
    })
    .expect("the new generation waits for the old one");
    let id = planned_group(server, &["A", "B"]);
    assert_ne!(id, "desk");
    let launch = Launch::Group(id.clone());
    // The old generation retires with the ordinary member stop; the new one
    // is owed, visible as reconfiguring.
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, before);
    assert!(group.members.iter().all(|m| m.stop_requested));
    assert!(server.launches().contains(&launch));
    let status = status(server);
    assert!(
        members_of(&status)
            .iter()
            .all(|o| o.transition == Some(Transition::Reconfiguring)),
        "{:?}",
        status.outputs
    );
    // Still held: nothing launches.
    server.launch_owed(false).unwrap();
    assert!(server.launches().contains(&launch));
    assert!(server.last_error.is_none());
    // The old generation is gone: the owed launch starts (and here stops at
    // the CPU kernel admission, recorded like any failed launch).
    let mut retired = server.groups.remove("desk").unwrap();
    kill_root(&mut retired);
    server
        .test_extinguish(RESTART_KEY, before, Instant::now())
        .unwrap();
    // The fixture's first generation is held too.
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    let server = &mut fixture.base.server;
    server
        .test_extinguish(RESTART_KEY, first.worker.ticket.request, Instant::now())
        .unwrap();
    for member in &retired.members {
        server.state.cancel(&member.expected.address.output);
        server
            .state
            .group_member_unbound(&member.expected.address.output)
            .unwrap();
    }
    server.launch_owed(false).unwrap();
    assert!(server.launches().is_empty(), "the launch was attempted");
    assert!(
        server.groups.contains_key(&id)
            || server.state.outputs["A"]
                .last_failure
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_some_and(|error| error.contains(&format!("launch of Shared group {id}"))),
        "{:?}",
        server.state.outputs["A"].last_failure
    );
}

/// An `apply` of an output next to a running Shared process is no rule of
/// that process: accepted, the process keeps running and stays planned.
#[test]
fn independent_apply_next_to_a_running_group_is_not_refused() {
    let mut fixture = running();
    let c = fixture.base.assignment("C");
    let server = &mut fixture.base.server;
    let before = generation(server);
    let result = run_accepted(server, apply_request(&[c], Some("C"), None));
    // Accepted: the CPU fixture has no engine to spawn, which is the only
    // possible failure here — never a rule of the Shared process.
    if let Err(error) = &result {
        assert_ne!(code(server, error), ErrorCode::NotSupported, "{error:#}");
        assert!(!format!("{error:#}").contains("Shared"), "{error:#}");
    }
    assert_eq!(generation(server), before, "the group keeps running");
    let saved = server.shared_desired.as_ref().unwrap();
    assert_eq!(saved.specifications().len(), 1, "the group is kept");
    assert!(saved.assignments().iter().any(|a| a.output == "C"));
}

/// Decision `shared/auto-topology`, transition 1: a command naming one
/// output of a running Shared process with its unchanged assignment keeps
/// the process; the plan keeps A with B.
#[test]
fn an_unchanged_apply_of_one_member_keeps_the_shared_process() {
    // The plan keeps A and B in `desk` (K2a seam): the test is about the
    // command path, not the planner's content facts.
    super::transaction_per_output::desk_planner();
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let before = generation(server);
    let member = server.desired["A"].clone();
    let revision = server.revision;
    run_accepted(server, apply_request(&[member], Some("A"), None))
        .expect("an unchanged member needs no launch");
    assert!(server.revision > revision, "accepted");
    assert_eq!(
        generation(server),
        before,
        "the Shared process keeps running"
    );
    let group = &server.groups["desk"];
    assert!(!group.stopping && group.members.iter().all(|m| !m.stop_requested));
    assert!(server.launches().is_empty());
}

#[test]
fn dissolving_a_running_group_keeps_its_members_as_independent_outputs() {
    use super::topology_detach::{first_frame, hand_in, member};

    let mut fixture = running_with_generation(None, restarted_group);
    let mut a = hand_in(&mut fixture, "A");
    let mut b = hand_in(&mut fixture, "B");
    let server = &mut fixture.base.server;
    let root = generation(server);
    for name in ["A", "B"] {
        assert!(server.group_member_shows(name, &server.desired[name]));
        assert!(server.state.outputs[name].pending.is_none());
    }
    run_accepted(
        server,
        Request::SetSettings {
            manager: wlr_control::protocol::ManagerSettings {
                shared_processes: Some(false),
                ..Default::default()
            },
        },
    )
    .expect("turning off Shared is accepted");
    assert!(server.shared_desired.is_none());
    assert_eq!(server.candidates.len(), 2);
    assert!(server.launches().is_empty());
    for name in ["A", "B"] {
        assert!(server.candidates.contains_key(name));
        assert_eq!(member(server, name).stage, MemberStage::Active);
        assert!(!member(server, name).stop_requested);
    }
    first_frame(server, &mut a, "A");
    assert!(member(server, "A").stop_requested);
    assert!(!member(server, "B").stop_requested);
    assert_eq!(server.candidates["A"].stage, Stage::RetiringOld);
    first_frame(server, &mut b, "B");
    assert!(member(server, "B").stop_requested);
    assert_eq!(server.candidates["B"].stage, Stage::RetiringOld);
    assert_eq!(generation(server), root);
}

/// Running generation over A, B and C.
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
    server.groups.insert("desk".into(), running);
    server.recovery.test_capability(&root);
    fixture
}

#[test]
fn a_removed_member_detaches_alone_and_an_added_one_runs_apart_without_room() {
    let mut fixture = running_three();
    fixture.base.low_memory();
    let other = fixture.base.scene_assignment("B").project;
    let server = &mut fixture.base.server;
    let before = generation(server);
    let mut b = server.desired["B"].clone();
    b.project = other;
    run_accepted(server, apply_request(&[b], Some("B"), None)).expect("B changes recipe");
    assert_eq!(planned_group(server, &["A", "C"]), "desk");
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, before, "no new generation");
    for member in &group.members {
        let removed = member.expected.address.output == "B";
        assert_eq!(
            member.stop_requested, removed,
            "{}",
            member.expected.address.output
        );
    }
    assert!(!server.launches().contains(&Launch::Group("desk".into())));
    assert!(
        server.launches().contains(&Launch::Output("B".into())),
        "B continues as an independent output once it detached"
    );
    // Adding a member cannot extend a running process, and there is no room for
    // another one of all three: A and B keep their picture.
    let mut fixture = running();
    fixture.base.low_memory();
    let server = &mut fixture.base.server;
    let mut c = server.desired["A"].clone();
    c.output = "C".into();
    run_accepted(server, apply_request(&[c], Some("C"), None)).expect("C joins the recipe");
    assert_eq!(planned_group(server, &["A", "B"]), "desk");
    assert_eq!(server.launches(), [Launch::Output("C".into())].into());
    assert!(
        !server.groups["desk"]
            .members
            .iter()
            .any(|m| m.stop_requested)
    );
}

#[test]
fn group_launch_waits_only_for_its_own_outputs() {
    let mut fixture = running();
    let root = fixture.base.root.clone();
    let server = &mut fixture.base.server;
    let members = server.groups["desk"].specification.members.clone();
    // The running generation holds A and B.
    assert!(!server.group_launch_ready("desk", &members));
    let mut other = members.clone();
    for (member, name) in other.iter_mut().zip(["C", "D"]) {
        member.output = name.into();
    }
    // A second group over C and D is not held back by group desk.
    assert!(server.group_launch_ready("next", &other));
    // An independent worker on C holds C only.
    let (worker, _peer) = fixture.base.cpu_worker("C");
    let server = &mut fixture.base.server;
    server.active.insert("C".into(), worker);
    assert!(!server.group_launch_ready("next", &other));
    let _ = root;
}

#[test]
fn an_in_place_property_of_a_running_group_goes_to_its_root() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    super::output_sets::with_properties(&server.desired["A"].project);
    let before = generation(server);
    change(server, |assignment| {
        assignment["properties"] = json!({"tint":{"type":"color","value":[1.0,0.0,0.0]}});
    })
    .expect("an in-place value needs no launch");
    assert_eq!(generation(server), before, "no new generation");
    assert!(server.launches().is_empty());
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|m| !m.stop_requested)
    );
    // The root got the value as an independent worker would.
    fixture
        .peer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let command = super::super::receive(&mut fixture.peer, MAX_BYTES).unwrap();
    assert_eq!(command["command"], "set-property", "{command}");
    assert_eq!(command["property"]["name"], "tint", "{command}");
}

/// Decision `groups/exhausted-sound-failures-start-silent`: an explicit user action gives a group running without sound
/// its sound back — an unchanged apply too, by the same rebuild as `start`.
#[test]
fn unchanged_apply_of_a_muted_running_group_brings_the_sound_back() {
    seam::assume_candidate_starts(true);
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let before = generation(server);
    mute(server);
    change(server, |_| {}).expect("the new generation waits for the old one");
    assert!(!server.group_muted("desk"), "sound requested again");
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, before);
    assert!(
        !group.crashed && group.error.is_none(),
        "a user rebuild is no fault"
    );
    assert!(group.members.iter().all(|m| !m.stop_requested));
    assert!(server.launches().contains(&Launch::Group("desk".into())));
}

/// A user stop of a group with sound: the controller's last write may meet
/// the already closed actor socket (`Connection refused`, train C, about half
/// of the stops). That is the retirement, not a failure (decision `groups/sound-error-during-stop-not-failure`); a
/// sound failure of a running group still takes the 700–703 path
/// (`shared_audio_fault_restarts_the_group_like_a_crashed_root`).
#[test]
fn sound_closing_during_a_user_stop_is_no_failure() {
    for whole_root in [false, true] {
        let mut fixture = restart_fixture();
        let group = fixture.group.as_mut().unwrap();
        // As stop_selection leaves it: every member asked to detach; with
        // `whole_root` the last detach already stopped the root as well.
        for member in &mut group.members {
            member.stop_requested = true;
        }
        group.stopping = whole_root;
        group_with_failing_audio(&mut fixture, true);
        let server = &mut fixture.base.server;
        observe_audio_failure(server);
        let group = &server.groups["desk"];
        assert!(!group.crashed, "whole_root={whole_root}");
        assert!(group.error.is_none(), "{:?}", group.error);
        assert!(
            group.members.iter().all(|m| m.stage != MemberStage::Failed),
            "members keep their own retirement"
        );
        assert!(!server.test_restarts(RESTART_KEY));
        assert!(server.last_error.is_none());
        assert!(server.nothing_stopped(), "no member needs recovery");
        assert!(process_restart(&status(server), "A").is_none());
    }
}

/// Member `name` of the running group waits for its absent output, as a
/// member whose monitor is unplugged: unbound, its transaction pending.
pub(super) fn wait_for_output(server: &mut Server, name: &str) {
    let group = server.groups.get_mut("desk").unwrap();
    let member = group
        .members
        .iter_mut()
        .find(|member| member.expected.address.output == name)
        .unwrap();
    member.stage = MemberStage::Waiting;
    member.committed = false;
    member.actual_confirmed = false;
    member.historical_presents = 0;
    member.expected.current = None;
    server.state.group_member_unbound(name).unwrap();
    assert!(server.state.outputs[name].pending.is_some());
}

/// One manager loop iteration: a poll fault becomes `last_error`.
fn tick(server: &mut Server) {
    if let Err(error) = server.poll() {
        server.last_error = Some(wlr_control::protocol::Problem::new(
            wlr_control::protocol::ProblemCode::InternalError,
            format!("{error:#}"),
        ));
    }
}

/// Decision `groups/stop-self-removed-root-not-failure` (train D live, repro 5b): a commit rebuilds a group whose
/// second member waits for its absent output. The root retires itself once
/// both members left and closes its channel before the manager's stop. That
/// stop failed with `Broken pipe`, became `last_error`, and the owed launch
/// never ran: the desk stayed empty, `reconfiguring`, until a restart.
#[test]
fn a_rebuild_with_a_waiting_member_launches_after_the_root_retired_itself() {
    // The break-before-make path (decision `shared/group-make-before-break`).
    let mut fixture = running();
    fixture.base.low_memory();
    let server = &mut fixture.base.server;
    let before = generation(server);
    wait_for_output(server, "B");
    change(server, |assignment| {
        // Raising the launch cap rebuilds the process while its absent
        // member still has the same wallpaper recipe and keeps its seat.
        assignment["fps"] = json!(60);
    })
    .expect("the new generation waits for the old one");
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    // The root's side: A detached, B's unbound session cancelled, clean
    // source and cleanup receipts, exit 0 and its channel closed.
    let group = server.groups.get_mut("desk").unwrap();
    assert!(group.members.iter().all(|member| member.stop_requested));
    group.members[0].stage = MemberStage::Detached;
    group.members[1].stage = MemberStage::CancelledUnbound;
    group.source_clean = Some(true);
    group.worker.clean = Some(true);
    for member in &group.members {
        let name = &member.expected.address.output;
        server.state.cancel(name);
        server.state.group_member_unbound(name).unwrap();
    }
    group.worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while group.worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "root did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    // It read both member stops before it closed.
    for _ in 0..2 {
        let command = super::super::receive(&mut fixture.peer, MAX_BYTES).unwrap();
        assert_eq!(command["command"], "shared-stop-member", "{command}");
    }
    fixture.peer = UnixStream::pair().unwrap().0;
    let server = &mut fixture.base.server;
    // The loop's group poll (the held stand-in scopes are no cgroups, so the
    // full poll runs once they are extinct below).
    if let Err(error) = server.poll_groups() {
        server.last_error = Some(wlr_control::protocol::Problem::new(
            wlr_control::protocol::ProblemCode::InternalError,
            format!("{error:#}"),
        ));
    }
    assert!(server.last_error.is_none(), "{:?}", server.last_error);
    let group = &server.groups["desk"];
    assert!(group.error.is_none(), "{:?}", group.error);
    assert!(group.stopping && !group.crashed);
    assert_eq!(group.members[1].stage, MemberStage::CancelledUnbound);
    // The old generation and the fixture's first one are extinct: the owed
    // launch starts (here it stops at the CPU kernel admission).
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    let server = &mut fixture.base.server;
    for request in [before, first.worker.ticket.request] {
        server
            .test_extinguish(RESTART_KEY, request, Instant::now())
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.launches().contains(&Launch::Group("desk".into())) {
        assert!(
            Instant::now() < deadline,
            "the owed launch never ran: {:?}",
            server.last_error
        );
        tick(server);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server
            .groups
            .get("desk")
            .is_some_and(|group| group.worker.ticket.request != before)
            || server.state.outputs["A"]
                .last_failure
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_some_and(|error| error.contains("launch of Shared group desk")),
        "{:?}",
        server.state.outputs["A"].last_failure
    );
}

/// Decision `groups/stop-self-removed-root-not-failure`: an unrecovered `last_error` stops automatic restarts, not a
/// launch a user command owes once the previous generation is gone.
#[test]
fn an_owed_launch_runs_despite_an_unrelated_manager_error() {
    let mut fixture = running();
    fixture.base.low_memory();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    let before = generation(server);
    change(server, |assignment| {
        assignment["project"] = json!(other);
    })
    .expect("the new generation waits for the old one");
    let mut retired = server.groups.remove("desk").unwrap();
    kill_root(&mut retired);
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    let server = &mut fixture.base.server;
    for request in [before, first.worker.ticket.request] {
        server
            .test_extinguish(RESTART_KEY, request, Instant::now())
            .unwrap();
    }
    for member in &retired.members {
        let name = &member.expected.address.output;
        server.state.cancel(name);
        server.state.group_member_unbound(name).unwrap();
    }
    server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::InternalError,
        "an unrelated poll fault",
    ));
    server.poll_owned_recovery().unwrap();
    assert!(server.launches().is_empty(), "the launch was attempted");
}

/// A stop to a root that already hung up is its own retirement, not an
/// error, even before the manager read the close (decision `groups/stop-self-removed-root-not-failure`).
#[test]
fn a_group_stop_after_the_root_hung_up_is_no_error() {
    let mut fixture = running();
    fixture.peer = UnixStream::pair().unwrap().0;
    let group = fixture.base.server.groups.get_mut("desk").unwrap();
    assert!(!group.worker.closed && group.worker.exit.is_none());
    group
        .stop(crate::manager_runtime::leave::Leave::test())
        .expect("EPIPE from a closed root is no failure");
    assert!(group.stopping);
    assert!(
        group.worker.stop_error.is_none(),
        "{:?}",
        group.worker.stop_error
    );
    kill_root(group);
}

/// Decision `groups/recover-clears-only-affected-members` (train D live): `recover` of a healthy group whose member
/// waits for its absent output is accepted and changes nothing; it failed
/// after accept with `candidate still requires retirement`.
#[test]
fn recover_of_a_healthy_group_with_a_waiting_member_changes_nothing() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let before = generation(server);
    // A presents: its transaction is committed.
    server.state.cancel("A");
    server.state.outputs.get_mut("A").unwrap().running = true;
    wait_for_output(server, "B");
    let revision = server.revision;
    run_accepted(server, Request::Recover { outputs: None })
        .expect("recover of a healthy group is accepted");
    assert!(server.revision > revision, "accepted");
    assert_eq!(generation(server), before, "no new generation");
    let group = &server.groups["desk"];
    assert!(!group.stopping && group.members.iter().all(|m| !m.stop_requested));
    assert_eq!(group.members[1].stage, MemberStage::Waiting);
    assert!(server.launches().is_empty());
    assert!(server.state.outputs["A"].running, "A keeps presenting");
    assert!(
        server.state.outputs["B"].pending.is_some(),
        "B keeps waiting"
    );
    assert!(server.last_error.is_none());
}

/// Decision `groups/no-desktop-policy-to-exiting-root` (D+ live): a rebuild of a running group lets every member go,
/// and the root retires itself and hangs up. A desktop policy pass in between
/// wrote to it, got `Broken pipe` and kept it as `last_error`, which then
/// refused the next group command. A retiring root gets no policy; the next
/// generation gets it under its own ticket.
#[test]
fn a_retiring_root_gets_no_desktop_policy_and_the_next_generation_does() {
    // The break-before-make path (decision `shared/group-make-before-break`).
    let mut fixture = running();
    fixture.base.low_memory();
    let other = fixture.base.assignment("C").project;
    let specification = fixture.base.server.groups["desk"].specification.clone();
    let owner = fixture.base.server.groups["desk"].owner.clone();
    let server = &mut fixture.base.server;
    let before = generation(server);
    change(server, |assignment| {
        assignment["project"] = json!(other);
    })
    .expect("the new generation waits for the old one");
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|m| m.stop_requested)
    );
    // The root retired itself: its channel is closed, the manager has not
    // read the close yet.
    fixture.peer = UnixStream::pair().unwrap().0;
    let server = &mut fixture.base.server;
    // An active reason makes the pass deliver to every holder.
    server
        .desktop
        .manual(&["A".into(), "B".into()], true)
        .unwrap();
    server
        .poll_desktop_policy()
        .expect("a retiring root is no delivery target");
    assert!(server.last_error.is_none(), "{:?}", server.last_error);
    assert!(
        !server
            .desktop_delivery
            .keys()
            .any(|(request, _)| *request == before),
        "nothing was delivered to the retiring generation"
    );
    // The old generation is gone; the next one runs and gets the policy.
    let mut retired = server.groups.remove("desk").unwrap();
    kill_root(&mut retired);
    for member in &specification.members {
        server.state.cancel(&member.output);
    }
    let next = synthetic_restarted_group(&mut fixture, &specification, &owner);
    let request = next.worker.ticket.request;
    assert_ne!(request, before);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), next);
    server.poll_desktop_policy().unwrap();
    assert!(server.last_error.is_none(), "{:?}", server.last_error);
    let message = super::super::receive(&mut fixture.peer, MAX_BYTES).unwrap();
    assert_eq!(message["command"], "desktop-pause", "{message}");
    assert_eq!(message["policy"]["request"], request, "{message}");
    for name in ["A", "B"] {
        assert_eq!(
            message["policy"]["members"][name]["paused"], true,
            "{message}"
        );
    }
}

/// Decision `groups/no-desktop-policy-to-exiting-root`: a root that hung up without being asked (a crash the
/// manager has not read yet) is the group's failure for `poll_groups`, not a
/// manager-wide error from the policy write.
#[test]
fn a_policy_write_to_a_root_that_hung_up_is_no_manager_error() {
    let mut fixture = running();
    fixture.peer = UnixStream::pair().unwrap().0;
    let server = &mut fixture.base.server;
    assert!(server.groups["desk"].takes_desktop_policy());
    server
        .desktop
        .manual(&["A".into(), "B".into()], true)
        .unwrap();
    server
        .poll_desktop_policy()
        .expect("EPIPE from the root is the group's own outcome");
    assert!(server.last_error.is_none(), "{:?}", server.last_error);
    let mut group = server.groups.remove("desk").unwrap();
    kill_root(&mut group);
}

/// A new wallpaper of `desk` applied with its rollback armed, the previous
/// generations retired, and the owed launch's generation dead before its
/// first frame (its root killed). Returns that generation, not yet polled,
/// the new project and the previous one.
fn group_failing_before_its_first_frame(
    fixture: &mut RuntimeFixture,
) -> (GroupWorker, std::path::PathBuf, std::path::PathBuf) {
    fixture.base.low_memory();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    let before = generation(server);
    let previous = server.desired["A"].project.clone();
    let now = Instant::now();
    for member in &server.groups["desk"].members {
        let address = &member.expected.address;
        server
            .state
            .group_member_bound(&address.output, address.ticket, now)
            .unwrap();
    }
    change(server, |assignment| {
        assignment["project"] = json!(other);
    })
    .expect("the new generation waits for the old one");
    let id = planned_group(server, &["A", "B"]);
    assert_ne!(id, "desk");
    assert!(server.rejections.armed("A"));
    assert!(server.rejections.armed("B"));
    // The old generation (and the fixture's never-run first one) retired.
    let mut retired = server.groups.remove("desk").unwrap();
    kill_root(&mut retired);
    server
        .test_extinguish(RESTART_KEY, before, Instant::now())
        .unwrap();
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    let server = &mut fixture.base.server;
    server
        .test_extinguish(RESTART_KEY, first.worker.ticket.request, Instant::now())
        .unwrap();
    for member in &retired.members {
        // The synthetic retirement releases the tickets of the still connected monitors.
        let address = &member.expected.address;
        server.state.cancel_ticket(&address.output, address.ticket);
    }
    // The owed launch ran: a new generation of the new wallpaper, still
    // preparing, whose root dies before its first frame.
    assert!(server.launches().contains(&Launch::Group(id.clone())));
    let specification = server
        .shared_desired
        .as_ref()
        .unwrap()
        .specifications()
        .remove(0);
    assert_eq!(specification.id, id);
    assert_eq!(specification.members[0].project, other);
    let mut owner = specification.members[0].clone();
    owner.output = format!("@shared:{id}");
    let mut failing = restarting_group(fixture, &specification, &owner);
    failing.worker.stage = Stage::Preparing;
    for member in &mut failing.members {
        member.stage = MemberStage::Preparing;
    }
    kill_root(&mut failing);
    (failing, other, previous)
}

/// Decision `manager/rollback-before-first-frame` (live P0 on train F): a new wallpaper of the group `desk`
/// failed before its first frame ("shared source profile does not support
/// local target copy"); the previous generation had already retired, both
/// members ended `recovery-required` and the desk stayed empty with the new
/// wallpaper saved. Now the previous assignment is saved again under a new
/// revision and relaunched by the owed launch; nothing needs `recover`, and
/// status keeps the rejection.
#[test]
fn a_group_wallpaper_failing_before_its_first_frame_relaunches_the_previous_one() {
    use wlr_control::protocol::{
        Event, RejectedCode, Stage as WireStage, Target, TransactionPhase,
    };
    let mut fixture = running();
    let (failing, other, previous) = group_failing_before_its_first_frame(&mut fixture);
    let failed = failing.worker.ticket.request;
    let id = failing.specification.id.clone();
    let key = failing.owner.output.clone();
    let server = &mut fixture.base.server;
    let revision = server.revision;
    server.groups.insert(id.clone(), failing);
    server
        .poll_groups()
        .expect("a failed launch is not a manager-wide error");
    assert!(server.last_error.is_none(), "{:?}", server.last_error);

    // The previous assignment is the saved intent again, under a new revision.
    assert!(server.revision > revision);
    assert!(server.desired.values().all(|a| a.project == previous));
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], server.revision);
    assert!(
        saved["desired"]["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["project"] == json!(previous)),
        "{saved}"
    );
    // Its launch is owed; nothing needs recover.
    let restored = planned_group(server, &["A", "B"]);
    assert!(server.launches().contains(&Launch::Group(restored)));
    let wire = status(server);
    assert!(server.nothing_stopped());
    assert!(
        wire.outputs
            .iter()
            .all(|output| output.stage != WireStage::RecoveryRequired && output.recovery.is_none()),
        "{:?}",
        wire.outputs
    );
    // The rejection of the Shared process shows on each of its outputs.
    let rejected = output_of(&wire, "A")
        .last_rejected
        .as_ref()
        .expect("last_rejected");
    assert_eq!(rejected.target, Target::Output("A".into()));
    assert_eq!(
        output_of(&wire, "B")
            .last_rejected
            .as_ref()
            .map(|rejected| &rejected.target),
        Some(&Target::Output("B".into()))
    );
    assert_eq!(rejected.code, RejectedCode::ActivationFailed);
    assert_eq!(rejected.project, other.display().to_string());
    // The rollback's own revision (the poll saves the failed generation's
    // state after it).
    assert!(rejected.revision > revision && rejected.revision <= server.revision);
    for name in ["A", "B"] {
        assert!(
            server.events.iter().any(|event| matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Failed,
                    output,
                    revision,
                    code: Some(RejectedCode::ActivationFailed),
                    ..
                } if output == name && *revision == rejected.revision
            )),
            "{name}: {:?}",
            server.events.iter().collect::<Vec<_>>()
        );
    }

    // The failed generation retires like a crashed one; then the previous
    // assignment launches (here it stops at the CPU kernel admission).
    server
        .test_extinguish(&key, failed, Instant::now())
        .unwrap();
    server.poll_groups().unwrap();
    assert!(
        !server.groups.contains_key(&id),
        "the failed generation retired"
    );
    server.launch_owed(false).unwrap();
    assert!(
        server.launches().is_empty(),
        "the previous assignment was launched"
    );
    // Its fallback was consumed: a second failure is the ordinary one.
    assert!(!server.rejections.armed("A"));
    assert!(!server.rejections.armed("B"));
    assert!(server.desired.values().all(|a| a.project == previous));
}

/// A group generation fails before its first frame and the rollback cannot
/// be saved (`persist` refuses: durability uncertain). The poll reports the
/// error, but the generation stays in `groups`: stopped, crashed and still
/// supervised until its scope proves its retirement, so `@shared:desk` is
/// not lost with it.
#[test]
fn a_group_whose_rollback_is_not_saved_stays_supervised() {
    let mut fixture = running();
    let (failing, _, _) = group_failing_before_its_first_frame(&mut fixture);
    let failed = failing.worker.ticket.request;
    let id = failing.specification.id.clone();
    let server = &mut fixture.base.server;
    server.uncertain = true;
    server.groups.insert(id.clone(), failing);
    let error = server
        .poll_groups()
        .expect_err("the unsaved rollback is the poll's error");
    assert!(format!("{error:#}").contains("durability"), "{error:#}");
    let group = server
        .groups
        .get(&id)
        .expect("the failed generation stays supervised");
    assert_eq!(group.worker.ticket.request, failed);
    assert!(group.stopping && group.crashed && group.error.is_some());
    assert_eq!(group.worker.stage, Stage::Retiring);
}

/// The saved assignment of `desk` dies before its first frame with nothing
/// armed to roll back to: after a manager restart, a group with live
/// SceneScript saved before such a group was refused (decision
/// `shared/live-scenescript-refused-before-accept`) fails in its group
/// process every time. The launch owes its change's `transaction` event as
/// an accepted `start` or `recover` does. Polled once: the root is stopped,
/// the members require recovery and the generation is still held until its
/// scope proves its retirement (`retire` proves it too, which settles the
/// members). Returns the failed generation's request and the revision the
/// change owes its event for.
fn group_failed_without_a_fallback(fixture: &mut RuntimeFixture, retire: bool) -> (u64, u64) {
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    let server = &mut fixture.base.server;
    server
        .test_extinguish(RESTART_KEY, first.worker.ticket.request, Instant::now())
        .unwrap();
    assert!(!server.rejections.armed("A"));
    assert!(!server.rejections.armed("B"));
    let mut failing = server.groups.remove("desk").unwrap();
    failing.worker.stage = Stage::Preparing;
    failing.audio_permitted = false;
    for member in &mut failing.members {
        member.stage = MemberStage::Preparing;
        member.committed = false;
        member.actual_confirmed = false;
        member.historical_presents = 0;
    }
    kill_root(&mut failing);
    let failed = failing.worker.ticket.request;
    server.groups.insert("desk".into(), failing);
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let owed = server
        .rejections
        .owed("A")
        .expect("the launch owes its change's event");
    server.events = Default::default();
    server
        .poll_groups()
        .expect("a failed launch is not a manager-wide error");
    let group = &server.groups["desk"];
    assert!(
        group.stopping && group.crashed,
        "the failed generation is held"
    );
    for name in ["A", "B"] {
        assert!(
            server.output_requires_recovery(name),
            "{name} requires recovery"
        );
    }
    if retire {
        server
            .test_extinguish(RESTART_KEY, failed, Instant::now())
            .unwrap();
        server.poll_groups().unwrap();
        assert!(
            !server.groups.contains_key("desk"),
            "the generation retired"
        );
    }
    (failed, owed)
}

/// A Shared process whose saved wallpaper fails before its first frame
/// without a rollback (live SceneScript saved before it was refused) used to
/// be stuck: `recover` relaunched the same failure, and a new assignment was
/// refused `recovery-required`. A new assignment of its outputs is the
/// user's way out: like `recover`, it clears the members' requirement and
/// launches (rule N21: per output, whether or not it shares a process).
#[test]
fn a_new_assignment_of_the_members_replaces_a_wallpaper_that_requires_recovery() {
    let mut fixture = running();
    let (failed, _) = group_failed_without_a_fallback(&mut fixture, false);
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    let revision = server.revision;
    // Accepted: a launch result after the intent may be the CPU refusal.
    let _ = change_members(server, |assignment| {
        assignment["project"] = json!(other);
    });
    assert!(server.revision > revision, "accepted");
    assert!(server.desired.values().all(|a| a.project == other));
    for name in ["A", "B"] {
        assert!(
            server.recovery_requirement(name).is_none(),
            "{name}: {:?}",
            server.launch_stop(name).cloned()
        );
    }
    // Its launch waits for the failed generation's retirement, then starts
    // (the CPU fixture stops it at the kernel admission, recorded like any
    // failed launch).
    let id = planned_group(server, &["A", "B"]);
    assert!(server.launches().contains(&Launch::Group(id.clone())));
    server
        .test_extinguish(RESTART_KEY, failed, Instant::now())
        .unwrap();
    server.poll_groups().unwrap();
    assert!(
        !server.groups.contains_key("desk"),
        "the failed one retired"
    );
    server.launch_owed(false).unwrap();
    assert!(server.launches().is_empty(), "the launch was attempted");
    assert!(
        server.groups.contains_key(&id)
            || server.state.outputs["A"]
                .last_failure
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_some_and(|error| error.contains(&format!("launch of Shared group {id}"))),
        "{:?}",
        server.state.outputs["A"].last_failure
    );
    assert!(
        status(server)
            .outputs
            .iter()
            .all(|output| output.stage != wlr_control::protocol::Stage::RecoveryRequired),
        "{:?}",
        status(server).outputs
    );
}

/// Direct regression for N21 (`Desired::renews`, decision
/// `protocol/v2-without-groups`). Shared off alone leaves recovery required,
/// settles the settings change per output, and waits for `recover` to launch
/// separate processes (decision `protocol/recovery-required-rejected-code`).
#[test]
fn shared_off_alone_keeps_recovery_of_separating_members() {
    use wlr_control::protocol::{
        Event, OutputSet, RejectedCode, Reply, ServerFrame, TransactionPhase,
    };

    let mut fixture = running();
    let (failed, _) = group_failed_without_a_fallback(&mut fixture, false);
    let server = &mut fixture.base.server;
    let revision = server.revision;
    let desired = server.desired.clone();
    let members = ["A", "B"];
    let recovery = members.map(|name| {
        server
            .recovery_requirement(name)
            .expect("the failed Shared member needs recovery")
            .clone()
    });
    server.events = Default::default();
    seam::record_separate_starts();
    let reply = run_accepted(
        server,
        Request::SetSettings {
            manager: wlr_control::protocol::ManagerSettings {
                shared_processes: Some(false),
                ..Default::default()
            },
        },
    )
    .expect("turning off Shared is accepted");
    let ServerFrame::Result {
        reply: Reply::Status(settings_status),
        ..
    } = reply
    else {
        panic!("expected set-settings status reply, received {reply:?}");
    };
    let accepted = settings_status.revision;
    assert_eq!(accepted, revision + 1);
    assert_eq!(server.revision, accepted);
    assert!(server.shared_desired.is_none());
    assert_eq!(server.desired, desired);
    for name in members {
        assert!(!server.launches().contains(&Launch::Output(name.into())));
    }
    let events = transactions(server);
    let mut failed_outputs = event_outputs(&events);
    failed_outputs.sort_unstable();
    assert_eq!(failed_outputs, members, "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::RecoveryRequired),
                applied: None,
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
    assert!(
        status(server)
            .outputs
            .iter()
            .all(|output| output.last_rejected.is_none())
    );

    for _ in 0..3 {
        server.poll_groups().unwrap();
        server.launch_owed(false).unwrap();
    }
    assert!(seam::separate_starts().is_empty());
    assert_eq!(transactions(server), events);
    for (name, problem) in members.into_iter().zip(&recovery) {
        assert!(!server.launches().contains(&Launch::Output(name.into())));
        assert_eq!(
            server.recovery_requirement(name),
            Some(problem),
            "{name} keeps the original recovery problem"
        );
    }

    server
        .test_extinguish(RESTART_KEY, failed, Instant::now())
        .unwrap();
    server.poll_groups().unwrap();
    assert!(server.groups.is_empty(), "the failed generation retired");
    assert!(seam::separate_starts().is_empty());
    assert_eq!(transactions(server), events);
    for (name, problem) in members.into_iter().zip(&recovery) {
        assert_eq!(server.recovery_requirement(name), Some(problem));
        assert!(!server.launches().contains(&Launch::Output(name.into())));
    }
    let previous = server.revision;
    let reply = run_accepted(
        server,
        Request::Recover {
            outputs: Some(OutputSet::new(members.map(String::from).into()).unwrap()),
        },
    )
    .expect("recover of both separate outputs is accepted");
    let ServerFrame::Result {
        reply:
            Reply::Accepted {
                revision: recovered,
                status: recovered_status,
            },
        ..
    } = reply
    else {
        panic!("expected accepted recover reply, received {reply:?}");
    };
    assert_eq!(recovered, previous + 1);
    assert_eq!(server.revision, recovered);
    assert_eq!(recovered_status.revision, recovered);
    let mut starts: Vec<_> = seam::separate_starts()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    starts.sort_unstable();
    assert_eq!(starts, members);
    assert!(
        server.group_candidates.is_empty()
            && server.groups.is_empty()
            && !server
                .launches()
                .iter()
                .any(|launch| matches!(launch, Launch::Group(_)))
    );
    // The seam records the separate start tickets without launching workers.
    for name in members {
        assert!(server.recovery_requirement(name).is_none());
        assert_eq!(server.rejections.owed(name), Some(recovered));
    }
}

/// A topology-only merge owes a change for both outputs, even when their
/// unchanged assignments require explicit recovery.
#[test]
fn shared_on_alone_keeps_recovery_of_merging_outputs() {
    use wlr_control::protocol::{
        Event, ManagerSettings, OutputSet, ProblemCode, RejectedCode, Reply, ServerFrame,
        TransactionPhase,
    };

    seam::assume_group_launches(true);
    seam::record_separate_starts();
    for with_apply in [false, true] {
        let mut fixture = super::super::tests::Fixture::new();
        let a = fixture.scene_assignment("A");
        let mut b = a.clone();
        b.output = "B".into();
        let assignments = [a, b];
        let server = &mut fixture.server;
        let settings = |shared_processes| ManagerSettings {
            shared_processes: Some(shared_processes),
            ..Default::default()
        };
        run_accepted(
            server,
            Request::SetSettings {
                manager: settings(false),
            },
        )
        .unwrap();
        server.recovery.test_capability(&fixture.root);
        let members = ["A", "B"];
        let mut desired = server.desired_edit();
        desired.assignments.extend(
            assignments
                .iter()
                .map(|assignment| (assignment.output.clone(), assignment.clone())),
        );
        server
            .commit_desired(
                &desired,
                members.map(String::from).into(),
                &Intent {
                    touched: members.map(String::from).into(),
                    again: BTreeSet::new(),
                    start: false,
                    asked: crate::manager_runtime::attempt::Asked::Edit,
                },
            )
            .unwrap();
        for name in members {
            server
                .test_stop(
                    name,
                    ProblemCode::ActivationFailed,
                    "test: failed before its first frame",
                )
                .unwrap();
            assert!(server.state.outputs[name].confirmed.is_none());
        }
        assert!(server.shared_desired.is_none());
        let recovery = members.map(|name| server.recovery_requirement(name).cloned());
        let launched = seam::launches().len();
        seam::record_separate_starts();
        let previous = server.revision;
        server.events = Default::default();

        let manager = settings(true);
        let request = if with_apply {
            apply_request(&assignments, None, Some(manager))
        } else {
            Request::SetSettings { manager }
        };
        let reply = run_accepted(server, request).expect("the Shared setting change is accepted");
        let accepted = match reply {
            ServerFrame::Result {
                reply: Reply::Status(status),
                ..
            } => status.revision,
            ServerFrame::Result {
                reply: Reply::Accepted { revision, .. },
                ..
            } => revision,
            _ => panic!("expected a successful settings change, received {reply:?}"),
        };
        assert_eq!(accepted, previous + 1);
        assert_eq!(server.revision, accepted);
        assert!(server.desktop.manager().shared_processes);
        let id = planned_group(server, &members);
        assert!(server.launches().is_empty());
        let events = transactions(server);
        assert_eq!(event_outputs(&events), members, "{events:?}");
        assert!(
            events.iter().all(|event| matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Failed,
                    revision,
                    code: Some(RejectedCode::RecoveryRequired),
                    applied: None,
                    ..
                } if *revision == accepted
            )),
            "{events:?}"
        );

        for _ in 0..3 {
            server.poll_groups().unwrap();
            server.launch_owed(false).unwrap();
            server.settle_transactions();
        }
        assert!(server.launches().is_empty());
        assert!(server.candidates.is_empty());
        assert!(server.group_candidates.is_empty() && server.groups.is_empty());
        assert!(seam::starts().is_empty() && seam::separate_starts().is_empty());
        assert_eq!(seam::launches().len(), launched);
        assert_eq!(transactions(server), events);
        for (name, problem) in members.into_iter().zip(&recovery) {
            assert_eq!(server.launch_stop(name), problem.as_ref());
            assert_eq!(server.rejections.owed(name), None);
        }

        let reply = run_accepted(
            server,
            Request::Recover {
                outputs: Some(OutputSet::one("A").unwrap()),
            },
        )
        .expect("recover of one Shared member recovers both");
        let ServerFrame::Result {
            reply:
                Reply::Accepted {
                    revision: recovered,
                    ..
                },
            ..
        } = reply
        else {
            panic!("expected accepted recover, received {reply:?}");
        };
        assert_eq!(recovered, accepted + 1);
        assert_eq!(server.revision, recovered);
        assert_eq!(planned_group(server, &members), id);
        assert_eq!(&seam::launches()[launched..], &[id]);
        assert!(seam::separate_starts().is_empty());
        assert_eq!(transactions(server), events);
        // The seam records the fresh Shared launch. Its first frames do
        // not run here, so both accepted recover transactions are owed.
        for name in members {
            assert!(server.recovery_requirement(name).is_none());
            assert_eq!(server.rejections.owed(name), Some(recovered));
        }
    }
}

/// An unchanged assignment of the members is no new intent: the
/// requirement stays and `recover` is still the action that clears it.
#[test]
fn an_unchanged_assignment_of_the_members_still_requires_recover() {
    let mut fixture = running();
    group_failed_without_a_fallback(&mut fixture, false);
    let server = &mut fixture.base.server;
    let revision = server.revision;
    let error = change_members(server, |_| {}).unwrap_err();
    assert_eq!(
        code(server, &error),
        ErrorCode::RecoveryRequired,
        "{error:#}"
    );
    assert_eq!(server.revision, revision, "nothing was saved");
}

/// A shared process that read other files than there are now is replaced for all
/// its outputs when the user picks the wallpaper again for one of them.
#[test]
fn choosing_the_same_wallpaper_with_changed_files_replaces_the_shared_process() {
    use crate::manager_runtime::topology_refusals::FilesVersion;

    seam::assume_candidate_starts(true);
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let chosen = server.desired["A"].clone();
    let read = FilesVersion::of(&chosen);
    server.groups.get_mut("desk").unwrap().worker.launched.files = Some(read);
    let choose = |server: &mut Server| {
        let assignments = wlr_control::protocol::OutputAssignments::new(vec![chosen.to_wire()]);
        run_accepted(
            server,
            Request::SetAssignment {
                assignments: assignments.unwrap(),
                wallpapers: Default::default(),
                expected_assignment: None,
            },
        )
        .expect("the user's choice is accepted");
    };
    choose(server);
    assert!(!server.groups["desk"].worker.files_changed);
    let project = chosen.project.join("project.json");
    let mut document: Value = serde_json::from_slice(&std::fs::read(&project).unwrap()).unwrap();
    document["title"] = json!("another");
    std::fs::write(&project, serde_json::to_vec(&document).unwrap()).unwrap();
    choose(server);
    assert!(server.groups["desk"].worker.files_changed);
    assert!(server.launch_owed_for("A") && server.launch_owed_for("B"));
}

/// The user picks the same wallpaper again for one member of a process that
/// failed: the process starts once more for every output it shows, as after
/// `recover`.
#[test]
fn choosing_the_same_wallpaper_of_one_member_restarts_its_process() {
    let mut fixture = running();
    let (failed, _) = group_failed_without_a_fallback(&mut fixture, false);
    let server = &mut fixture.base.server;
    let chosen = server.desired["A"].to_wire();
    run_accepted(
        server,
        Request::SetAssignment {
            assignments: wlr_control::protocol::OutputAssignments::new(vec![chosen]).unwrap(),
            wallpapers: Default::default(),
            expected_assignment: None,
        },
    )
    .expect("the user's choice is accepted");
    let accepted = server.revision;
    for name in ["A", "B"] {
        assert!(!server.output_requires_recovery(name), "{name}");
        assert_eq!(server.rejections.owed(name), Some(accepted), "{name}");
    }
    let id = planned_group(server, &["A", "B"]);
    assert!(server.launches().contains(&Launch::Group(id)));
    assert!(
        server.recovery.has_generation(failed),
        "it waits for the end"
    );
}

/// Decision `protocol/transaction-terminal-event`: a group change whose
/// rollback cannot be saved still ends in its one `transaction` `failed`
/// (with the code) before the poll reports the error; before, the client
/// waited for an event that never came.
#[test]
fn an_unsaved_group_rollback_still_ends_the_change_failed() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = running();
    let (failing, _, _) = group_failing_before_its_first_frame(&mut fixture);
    let server = &mut fixture.base.server;
    assert!(server.rejections.owed("A").is_some(), "the change owes");
    assert!(server.rejections.owed("B").is_some(), "the change owes");
    server.events = Default::default();
    server.uncertain = true;
    server
        .groups
        .insert(failing.specification.id.clone(), failing);
    server
        .poll_groups()
        .expect_err("the unsaved rollback is the poll's error");
    let events = transactions(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
                ..
            }
        )),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);
}

/// Decision `protocol/transaction-terminal-event`: a group generation that
/// fails before its first frame with no rollback armed (after `start`,
/// `recover`, a new membership) ends its change in one `transaction`
/// `failed` with the code; nothing is rolled back.
#[test]
fn a_group_failing_without_a_rollback_ends_its_change_failed() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = running();
    let (_, accepted) = group_failed_without_a_fallback(&mut fixture, false);
    let server = &fixture.base.server;
    let events = transactions(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);
    assert!(
        status(server)
            .outputs
            .iter()
            .all(|output| output.last_rejected.is_none()),
        "no rollback"
    );
}

/// Decision `protocol/transaction-terminal-event`: an owed group launch that
/// fails to start (here the runtime marker cannot be saved) ends its change
/// in one `transaction` `failed` and is the manager's error.
#[test]
fn a_failed_owed_group_launch_ends_its_change_failed() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = running();
    group_failed_without_a_fallback(&mut fixture, true);
    let server = &mut fixture.base.server;
    for name in ["A", "B"] {
        server.recover_output(name);
    }
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let accepted = server.revision;
    server.events = Default::default();
    server.uncertain = true;
    server.launch_owed(false).unwrap();
    assert!(server.launches().is_empty());
    assert!(
        server.state.outputs["A"]
            .last_failure
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .is_some_and(|error| error.contains("launch of Shared group desk")),
        "{:?}",
        server.state.outputs["A"].last_failure
    );
    let events = transactions(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationFailed),
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);
}
