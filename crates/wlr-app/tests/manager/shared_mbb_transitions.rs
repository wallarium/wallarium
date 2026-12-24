//! A Shared process can prepare a new generation alongside the running one
//! (decision `shared/group-make-before-break`). Break-before-make is the
//! fallback. Commands stop selected members by ticket and can retire the
//! entire candidate before handoff (decision `shared/output-owners`).
//!
//! The fit estimate reads the fixture's memory files. The candidate lifecycle
//! is observed through `transitions::seam`, which records starts and retirements.
use super::mbb::{MbbFixture, prepare_candidate_member};
use super::phase_b::wait_for_output;
use super::*;
use crate::manager_runtime::group_runtime::output_owners::{GroupSlot, Owner};
use crate::manager_runtime::group_runtime::transitions::seam;
use crate::manager_runtime::group_runtime::{CandidateFit, GroupSwitch, Launch};
use crate::manager_runtime::rejection::Subject;
use crate::manager_runtime::tests::run_accepted;
use wlr_control::protocol::RejectedCode::{ActivationFailed, Superseded};
use wlr_control::protocol::TransactionPhase::{Committed, Failed};
use wlr_control::protocol::{
    Event, OutputSet, RejectedCode, Reply, Request, ServerFrame, TransactionPhase,
};

/// The restart fixture with its healthy generation running and the group
/// capability granted, so commands get past the pre-offer checks.
fn running() -> RuntimeFixture {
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
    server.groups.insert("desk".into(), running);
    server.recovery.test_capability(&root);
    fixture
}

/// Every member of `desk` on `project`, accepted (`change_members`).
fn apply_project(server: &mut Server, project: &std::path::Path) -> Result<()> {
    let revision = server.revision;
    let result = change_members(server, |assignment| {
        assignment["project"] = json!(project);
    });
    assert!(
        server.revision > revision,
        "the change was accepted: {result:?}"
    );
    result
}

fn running_untouched(server: &Server) -> bool {
    let group = &server.groups["desk"];
    !group.stopping && group.members.iter().all(|member| !member.stop_requested)
}

#[test]
fn another_wallpaper_prepares_a_candidate_next_to_the_running_generation() {
    seam::assume_candidate_starts(true);
    let mut fixture = running();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    assert_eq!(server.group_switch("desk"), GroupSwitch::MakeBeforeBreak);
    let before = server.groups["desk"].worker.ticket.request;
    apply_project(server, &other).expect("the candidate is owed, not refused");
    let id = planned_group(server, &["A", "B"]);
    assert_ne!(id, "desk");
    // The running generation keeps showing; the new one is a candidate.
    assert_eq!(server.groups["desk"].worker.ticket.request, before);
    assert!(running_untouched(server), "make-before-break keeps it");
    assert_eq!(
        seam::starts(),
        std::slice::from_ref(&id),
        "a candidate start was asked"
    );
    // Owed until the candidate becomes the group's generation.
    assert!(server.launches().contains(&Launch::Group(id)));
}

#[test]
fn two_generations_that_do_not_fit_take_the_old_path() {
    let mut fixture = running();
    fixture.base.low_memory();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    let fit = server.candidate_fits("desk");
    assert!(
        matches!(&fit, CandidateFit::Exceeds { reason } if reason.contains("MemAvailable")),
        "unexpected group fit: {fit:?}"
    );
    // For the same wallpaper nothing goes.
    assert_eq!(server.group_switch("desk"), GroupSwitch::Apart);
    apply_project(server, &other).expect("the new generation waits for the old one");
    let id = planned_group(server, &["A", "B"]);
    assert_ne!(id, "desk");
    let group = &server.groups["desk"];
    assert!(group.members.iter().all(|member| member.stop_requested));
    assert!(server.launches().contains(&Launch::Group(id)));
    assert!(seam::starts().is_empty(), "no candidate");
}

/// A Scene group switching to a Web wallpaper is weighed as one browser
/// generation (decision `shared/web-groups`, «Память кандидата»), not as the
/// 1 GiB floor of an unknown project: memory for 640 MiB ×1.25 + reserve but
/// not for the floor keeps make-before-break; less is refused with the reason.
#[test]
fn web_candidate_of_another_project_is_estimated_from_its_shape() {
    use crate::manager_runtime::tests::write_memory;

    seam::assume_candidate_starts(true);
    super::transaction_per_output::desk_planner();
    let mut fixture = running();
    let web = fixture.base.web_assignment("W").project;
    let root = fixture.base.root.clone();
    let server = &mut fixture.base.server;
    apply_project(server, &web).expect("the candidate is owed, not refused");
    assert_eq!(planned_group(server, &["A", "B"]), "desk");
    let group = server.groups.get_mut("desk").unwrap();
    // Both outputs show one viewport of the running generation: one view.
    for (index, member) in group.members.iter_mut().enumerate() {
        member.expected.current = Some(FrameContext {
            binding: binding(index as u64 + 1),
            sequence: 1,
            confirmation: 1,
        });
    }
    // 640 MiB ×1.25 = 800 + reserve 1024 ≤ 2200 < 1 GiB ×1.25 + 1024 = 2304.
    write_memory(&root, 16 * 1024, 2200);
    assert_eq!(server.candidate_fits("desk"), CandidateFit::Fits);
    write_memory(&root, 16 * 1024, 1800);
    let fit = server.candidate_fits("desk");
    assert!(
        matches!(&fit, CandidateFit::Exceeds { reason } if reason.contains("need 640 MiB")),
        "unexpected group fit: {fit:?}"
    );
    // A member without a current binding leaves the shape unread: the floor.
    server.groups.get_mut("desk").unwrap().members[1]
        .expected
        .current = None;
    write_memory(&root, 16 * 1024, 2200);
    let fit = server.candidate_fits("desk");
    assert!(
        matches!(&fit, CandidateFit::Exceeds { reason } if reason.contains("need 1024 MiB")),
        "unexpected group fit: {fit:?}"
    );
}

#[test]
fn nothing_shown_to_keep_is_break_before_make() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let group = server.groups.get_mut("desk").unwrap();
    group.worker.stage = Stage::Preparing;
    for member in &mut group.members {
        member.stage = MemberStage::Preparing;
    }
    assert_eq!(server.group_switch("desk"), GroupSwitch::BreakBeforeMake);
}

/// The fixture's candidate prepares project C while the saved assignment is
/// the running generation's: save C as its command did.
fn candidate_saved(fixture: &mut MbbFixture) -> std::path::PathBuf {
    // These lifecycle tests hand in a replacement for the same process id.
    super::transaction_per_output::desk_planner();
    let candidate = fixture.server().group_candidates.remove("desk").unwrap();
    let other = candidate.specification.members[0].project.clone();
    // The command's start is the fixture's candidate.
    seam::assume_candidate_starts(true);
    apply_project(fixture.server(), &other).expect("candidate owed");
    seam::assume_candidate_starts(false);
    fixture
        .server()
        .group_candidates
        .insert("desk".into(), candidate);
    other
}

#[test]
fn quiesce_before_takeover_finishes_both_assignment_debts() {
    use crate::manager_runtime::tests::{shutdown_subscription, subscription_transactions_to_eof};

    let mut fixture = MbbFixture::new();
    let (mut publisher, accept_stop, subscriber) = shutdown_subscription(fixture.server());
    let wanted = candidate_saved(&mut fixture);
    fixture.prepare(0);
    let candidate = fixture.candidate;
    let server = fixture.server();
    let revision = server.revision;
    let offer = revision + 1;
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(revision));
    }
    let last_rejected = ["A", "B"].map(|name| server.rejections.wire(name));
    assert_eq!(
        server.quiesce_abortable_candidates(),
        [("desk".to_owned(), candidate)]
    );
    publisher.publish(server);

    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    let (stream, _requester) = UnixStream::pair().unwrap();
    // Enter the accepted path without requiring a systemd ExecStop peer.
    server.enter_quiesce(
        Quiesce {
            id: 1,
            stream,
            saved: Some(saved),
            from_revision: revision,
        },
        offer,
        true,
    );
    assert!(server.group_candidates["desk"].stopping);
    for receipt in [
        json!({"event":"shared-source-retired","request":candidate,"clean":true}),
        json!({"event":"retired","request":candidate,"clean":true,"ok":true,"error":null}),
    ] {
        send(&mut fixture.runtime.peer, &receipt).unwrap();
    }
    fixture.poll_until("the aborted candidate retired", |server| {
        server.group_candidates.is_empty()
    });
    for _ in 0..2 {
        fixture.poll();
        publisher.publish(fixture.server());
    }
    let server = fixture.server();
    publisher.close(server);
    accept_stop.stop();
    assert_eq!(
        subscription_transactions_to_eof(subscriber),
        ["A", "B"].map(|output| Event::Transaction {
            output: output.to_owned(),
            phase: Failed,
            revision,
            message: Some(format!("superseded by quiesce (revision {offer})")),
            code: Some(Superseded),
            applied: None,
        })
    );
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), None);
        assert_eq!(server.desired[name].project, wanted);
    }
    assert_eq!(
        ["A", "B"].map(|name| server.rejections.wire(name)),
        last_rejected
    );
}

/// Starts a real command's newly planned candidate with a CPU stand-in root.
fn start_planned_candidate(
    fixture: &mut RuntimeFixture,
    project: &std::path::Path,
) -> (String, UnixStream) {
    let server = &mut fixture.base.server;
    let mut assignments = server.desired.clone();
    for assignment in assignments.values_mut() {
        assignment.project = project.to_owned();
    }
    let planned = server.planned(&assignments, &server.enabled);
    let id = planned
        .group_of("A")
        .expect("the new wallpaper shares")
        .id
        .clone();
    assert_ne!(id, "desk");
    let scopes = fixture.base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let (worker, peer) = fixture.base.cpu_worker(&format!("@shared:{id}"));
    seam::hand_in_group_root(worker, scopes);
    let server = &mut fixture.base.server;
    apply_project(server, project).expect("the candidate is accepted");
    assert_eq!(planned_group(server, &["A", "B"]), id);
    assert_eq!(server.group_candidates[&id].replaces, None);
    server.output_owners_invariant().unwrap();
    (id, peer)
}

/// Decision `shared/group-candidate-absent-output`: changing the wallpaper
/// of the whole process lets A activate while B keeps waiting in Shared.
#[test]
fn another_wallpaper_keeps_a_waiting_member_in_the_group() {
    let mut fixture = running();
    let project = fixture.base.scene_assignment("C").project;
    wait_for_output(&mut fixture.base.server, "B");
    seam::record_separate_starts();

    // The fit seam defaults to Fits. The handed-in root lets the real
    // make-before-break launch allocate tickets and start the candidate.
    let (id, _peer) = start_planned_candidate(&mut fixture, &project);
    let server = &mut fixture.base.server;
    assert_eq!(seam::starts(), std::slice::from_ref(&id));
    assert!(running_untouched(server));

    let mut candidate = server.group_candidates.remove(&id).unwrap();
    assert_eq!(
        candidate
            .specification
            .members
            .iter()
            .map(|assignment| assignment.output.as_str())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    assert!(
        candidate
            .specification
            .members
            .iter()
            .all(|assignment| assignment.project == project)
    );
    prepare_candidate_member(server, &mut candidate, 0).unwrap();
    server.advance_group_candidate(&mut candidate).unwrap();
    assert_eq!(candidate.candidate_phase, Some(CandidatePhase::Activating));
    assert_eq!(candidate.members[0].stage, MemberStage::Submitted);
    assert_eq!(candidate.members[1].stage, MemberStage::Waiting);
    server.group_candidates.insert(id, candidate);
    assert!(
        running_untouched(server),
        "A's first frame is still pending"
    );
    assert!(!server.launches().contains(&Launch::Output("B".into())));
    assert!(seam::separate_starts().is_empty());
    server.output_owners_invariant().unwrap();
}

#[test]
fn an_unclean_displaced_worker_delays_only_its_own_output_until_the_scope_proves_it() {
    use std::io::Write;

    use crate::manager::Connection;
    use crate::manager_runtime::tests::Fixture;
    use wlr_control::protocol::{ManagerSettings, Stage as WireStage};

    super::transaction_per_output::desk_planner();
    let mut base = Fixture::new();
    let a = base.scene_assignment("A");
    let b = Assignment {
        output: "B".into(),
        ..a.clone()
    };
    base.install(vec![a, b]);
    let scopes = base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let (old_a, _old_a_peer) = base.failing_worker("A");
    let (mut b_exit, b_exit_gate) = UnixStream::pair().unwrap();
    let (old_b, mut old_b_peer) = base.cpu_worker_with_exit_gate("B", b_exit_gate);
    let (root, peer) = base.cpu_worker("@shared:desk");
    seam::hand_in_group_root(root, scopes.clone());

    let server = &mut base.server;
    let mut settings = server.desktop.manager();
    settings.shared_processes = false;
    server.desktop.set_manager(settings).unwrap();
    server.recovery.test_capability(&scopes);
    for (name, mut worker) in [("A", old_a), ("B", old_b)] {
        worker.ticket = server.state.reserve_group_root().unwrap();
        server
            .recovery
            .test_hold_removable_generation(name, worker.ticket, &scopes);
        let output = server.state.outputs.get_mut(name).unwrap();
        output.connection = Connection::Present;
        output.running = true;
        server.enabled.insert(name.into());
        server.active.insert(name.into(), worker);
    }
    let old_a = server.active["A"].ticket;
    let old_b = server.active["B"].ticket;
    let a_scope_events = scopes.join(format!("worker-{}/cgroup.events", old_a.request));
    fs::write(&a_scope_events, b"populated 1\n").unwrap();

    let mut fixture = MbbFixture {
        runtime: RuntimeFixture {
            base,
            group: None,
            peer,
        },
        running_peer: UnixStream::pair().unwrap().0,
        running: 0,
        candidate: 0,
    };
    let server = fixture.server();
    let reply = run_accepted(
        server,
        Request::SetSettings {
            manager: ManagerSettings {
                shared_processes: Some(true),
                ..ManagerSettings::default()
            },
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Status(status),
        ..
    } = reply
    else {
        panic!("expected settings status, got {reply:?}");
    };
    let accepted = status.revision;
    assert_eq!(server.rejections.owed("A"), Some(accepted));
    assert_eq!(server.rejections.owed("B"), Some(accepted));
    let group = &server.group_candidates["desk"];
    assert_eq!(group.replaces, None);
    let generation = group.worker.ticket.request;
    let pid = group.worker.owned.id();
    fixture.candidate = generation;

    fixture.present_all();
    // A exits without a retirement receipt. B acknowledges before it can exit.
    send(
        &mut old_b_peer,
        &json!({"event":"retired","request":old_b.request,"clean":true,"ok":true}),
    )
    .unwrap();
    b_exit.write_all(b"x").unwrap();
    fixture.poll_until("A quarantined and old B retired", |server| {
        server
            .quarantine
            .iter()
            .any(|worker| worker.ticket == old_a)
            && !server.recovery.has_generation(old_b.request)
    });
    let server = fixture.server();
    assert!(
        !server.output_requires_recovery("A"),
        "its scope may still tell"
    );
    assert!(server.recovery_requirement("B").is_none());
    assert_eq!(
        server.group_candidates["desk"].candidate_phase,
        Some(CandidatePhase::RetiringOld)
    );
    assert!(matches!(
        server.owners("A").showing,
        Some(Owner::Member {
            id: "desk",
            slot: GroupSlot::Candidate,
            ..
        })
    ));

    // Scope extinction lets the candidate promote, and proves the end of old A.
    fs::write(a_scope_events, b"populated 0\n").unwrap();
    fixture.poll_until("the merge candidate promoted", |server| {
        !server.group_candidates.contains_key("desk")
    });
    let server = fixture.server();
    server.settle_transactions();
    let status = server.wire_status(&mut Default::default());
    let output = |name: &str| {
        status
            .outputs
            .iter()
            .find(|output| output.name == name)
            .unwrap()
    };
    assert_eq!(output("B").stage, WireStage::Active);
    assert_eq!(output("B").generation, Some(generation));
    assert!(output("B").last_failure.is_none());
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, generation);
    assert_eq!(group.worker.owned.id(), pid);
    assert!(!group.stopping && !group.crashed && group.worker.exit.is_none());
    assert_eq!(output("A").stage, WireStage::Active);
    assert_eq!(output("A").recovery, None);

    let transactions = |name: &str| -> Vec<_> {
        server
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Transaction {
                    output,
                    revision,
                    phase,
                    code,
                    ..
                } if output == name => Some((*revision, *phase, *code)),
                _ => None,
            })
            .collect()
    };
    for name in ["A", "B"] {
        assert_eq!(transactions(name), [(accepted, Committed, None)], "{name}");
    }
}

#[test]
fn a_command_that_still_wants_the_candidate_keeps_it() {
    let mut fixture = running();
    let other = fixture.base.scene_assignment("C").project;
    let (id, _peer) = start_planned_candidate(&mut fixture, &other);
    let server = &mut fixture.base.server;
    let candidate = server.group_candidates[&id].worker.ticket;
    apply_project(server, &other).expect("unchanged");
    assert_eq!(planned_group(server, &["A", "B"]), id);
    assert!(seam::retirements().is_empty());
    assert_eq!(server.group_candidates[&id].worker.ticket, candidate);
    assert!(running_untouched(server));
    server.output_owners_invariant().unwrap();
}

#[test]
fn a_newer_command_supersedes_the_live_candidate() {
    let mut fixture = running();
    let shown = fixture.base.server.desired.clone();
    let other = fixture.base.scene_assignment("C").project;
    let (id, _peer) = start_planned_candidate(&mut fixture, &other);
    let newer = fixture.base.scene_assignment("D").project;
    let server = &mut fixture.base.server;
    apply_project(server, &newer).expect("a newer candidate is owed");
    assert_eq!(
        seam::retirements(),
        [(id.clone(), "superseded by a newer command".to_owned())]
    );
    assert!(running_untouched(server), "the running generation stays");
    let next = planned_group(server, &["A", "B"]);
    assert!(server.launches().contains(&Launch::Group(next.clone())));
    // The rollback target is still what is shown, not the superseded
    // candidate's assignment.
    let subject = Subject::Group(next);
    assert!(server.rejections.armed("A"));
    assert!(server.rejections.armed("B"));
    assert!(
        server
            .reject_assignment(&subject, RejectedCode::ActivationFailed, "test")
            .unwrap()
    );
    assert_eq!(server.desired, shown);
    assert_eq!(planned_group(server, &["A", "B"]), "desk");
    server.output_owners_invariant().unwrap();
}

#[test]
fn going_back_to_the_shown_wallpaper_keeps_the_running_generation() {
    let mut fixture = running();
    let shown = fixture.base.server.desired["A"].project.clone();
    let other = fixture.base.scene_assignment("C").project;
    let (id, _peer) = start_planned_candidate(&mut fixture, &other);
    let server = &mut fixture.base.server;
    let running = server.groups["desk"].worker.ticket;
    apply_project(server, &shown).expect("nothing to launch");
    assert_eq!(
        seam::retirements(),
        [(id, "superseded by a newer command".into())]
    );
    assert_eq!(planned_group(server, &["A", "B"]), "desk");
    assert_eq!(server.groups["desk"].worker.ticket, running);
    assert!(running_untouched(server));
    assert!(
        server.launches().is_empty(),
        "the running generation shows it already"
    );
    server.output_owners_invariant().unwrap();
}

#[test]
fn stop_retires_the_candidate_too() {
    let mut fixture = MbbFixture::new();
    candidate_saved(&mut fixture);
    let server = fixture.server();
    run_accepted(server, Request::Stop { outputs: None }).expect("stop");
    assert_eq!(
        seam::retirements(),
        [("desk".to_owned(), "stopped".to_owned())]
    );
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested)
    );
    assert!(!server.launches().contains(&Launch::Group("desk".into())));
}

fn stop_members(server: &mut Server, outputs: &[&str]) {
    let outputs = OutputSet::new(outputs.iter().map(|name| (*name).to_owned()).collect()).unwrap();
    let before = server.revision;
    let reply = run_accepted(
        server,
        Request::Stop {
            outputs: Some(outputs),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted stop, got {reply:?}");
    };
    assert_eq!(revision, before + 1);
    assert_eq!(server.revision, revision);
    server.output_owners_invariant().unwrap();
}

fn assert_transactions(
    server: &Server,
    expected: &[(&str, u64, TransactionPhase, Option<RejectedCode>)],
) {
    let actual: Vec<_> = server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                revision,
                phase,
                code,
                ..
            } => Some((output.as_str(), *revision, *phase, *code)),
            _ => None,
        })
        .collect();
    assert_eq!(actual, expected);
}

fn acknowledge_candidate_detach(fixture: &mut MbbFixture, index: usize) {
    let group = &fixture.server().group_candidates["desk"];
    let root = group.worker.ticket.request;
    let member = &group.members[index];
    let address = member.expected.address.clone();
    let binding = member.expected.current.unwrap().binding;
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: member.stop_nonce.unwrap(),
        expected: binding,
    };
    let peer = &mut fixture.runtime.peer;
    let stop = receive(peer, 4096).unwrap();
    assert_eq!(stop["command"], "shared-stop-member");
    assert_eq!(stop["output"], address.output);
    assert_eq!(stop["member_request"], address.ticket.request);
    assert_eq!(stop["member_connection"], address.ticket.connection);
    assert_eq!(stop["nonce"], request.sequence);
    send(
        peer,
        &json!({"event":"shared-member-stop-target","request":root,
        "output":address.output,"member_request":address.ticket.request,
        "member_connection":address.ticket.connection,
        "withdrawal":crate::manager_visual::request_value(request)}),
    )
    .unwrap();
    let message = Message::Member {
        address,
        event: MemberEvent::Detached(wlr_platform::VisualWithdrawalReceipt { request, binding }),
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        peer,
        &json!({"event":"shared-member","request":root,"message":message}),
    )
    .unwrap();
}

fn finish_stopped_candidate(fixture: &mut MbbFixture) {
    let root = fixture.candidate;
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-source-retired","request":root,"clean":true}),
    )
    .unwrap();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"retired","request":root,"clean":true,"ok":true}),
    )
    .unwrap();
    fixture.poll_until("the stopped candidate retired", |server| {
        server.output_owners_invariant().unwrap();
        assert!(
            server
                .groups
                .values()
                .all(|group| group.worker.ticket.request != root)
        );
        server.group_candidates.is_empty()
    });
}

// не запускался
#[test]
fn stopping_a_showing_candidate_member_keeps_its_sibling_through_commit() {
    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    let project = fixture.arm();
    let server = fixture.server();
    let accepted = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.output_owners_invariant().unwrap();
    fixture.present_all();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    let group = &server.group_candidates["desk"];
    let root = group.worker.ticket;
    let pid = group.worker.owned.id();
    let b_ticket = group.members[1].expected.address.ticket;
    assert!(matches!(server.owners("A").showing,
        Some(Owner::Member { slot: GroupSlot::Candidate, address, .. })
        if address == &group.members[0].expected.address));
    received_commands(&mut fixture.runtime.peer);

    let server = fixture.server();
    stop_members(server, &["A"]);
    let group = &server.group_candidates["desk"];
    assert_eq!(group.worker.ticket, root);
    assert_eq!(group.worker.owned.id(), pid);
    assert!(!group.stopping);
    assert_eq!(group.members[0].stage, MemberStage::Detaching);
    assert!(server.state.outputs["A"].candidate.is_none());
    assert!(server.owners("A").showing.is_none());
    assert!(matches!(server.owners("B").showing,
        Some(Owner::Member { slot: GroupSlot::Candidate, address, .. }) if address.ticket == b_ticket));

    acknowledge_candidate_detach(&mut fixture, 0);
    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(
        server.group_candidates["desk"].members[0].stage,
        MemberStage::Detached
    );
    fixture.retire_running();
    fixture.server().output_owners_invariant().unwrap();
    fixture.poll_until("B committed under the candidate root", |server| {
        server.output_owners_invariant().unwrap();
        server.groups.get("desk").is_some_and(|group| {
            group.worker.ticket == root && group.members[1].stage == MemberStage::Active
        })
    });
    let server = fixture.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    let group = &server.groups["desk"];
    assert_eq!(group.worker.owned.id(), pid);
    assert_eq!(group.members[0].stage, MemberStage::Detached);
    assert!(group.members[1].committed);
    assert!(matches!(server.owners("B").showing,
        Some(Owner::Member { slot: GroupSlot::Running, address, .. }) if address.ticket == b_ticket));
    assert_eq!(
        server.state.outputs["B"]
            .confirmed
            .as_ref()
            .unwrap()
            .project,
        project
    );
    assert!(server.state.outputs["B"].last_failure.is_none());
    assert!(!server.rejections.owes("A"));
    assert_transactions(
        server,
        &[
            ("A", accepted, Failed, Some(Superseded)),
            ("B", accepted, Committed, None),
        ],
    );
}

// не запускался
#[test]
fn stopping_a_preparing_candidate_member_keeps_its_siblings_ticket_and_revision() {
    let mut fixture = MbbFixture::new();
    fixture.server().output_owners_invariant().unwrap();
    let project = candidate_saved(&mut fixture);
    let accepted = fixture.server().revision;
    fixture.prepare(1);
    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.rejections.owed("A"), Some(accepted));
    assert_eq!(server.rejections.owed("B"), Some(accepted));
    let group = &server.group_candidates["desk"];
    assert!(matches!(
        group.candidate_phase,
        Some(CandidatePhase::Preparing { .. })
    ));
    let root = group.worker.ticket;
    let pid = group.worker.owned.id();
    let a = group.members[0].expected.address.clone();
    let b_ticket = group.members[1].expected.address.ticket;

    stop_members(server, &["A"]);
    let stop_revision = server.revision;
    assert!(!server.group_candidates["desk"].stopping);
    assert!(server.state.outputs["A"].candidate.is_none());
    assert_eq!(
        server.state.outputs["B"]
            .candidate
            .as_ref()
            .map(|slot| slot.ticket),
        Some(b_ticket)
    );
    assert!(matches!(
        server.owners("B").preparing,
        Some(Owner::Member { slot: GroupSlot::Candidate, address, .. }) if address.ticket == b_ticket
    ));
    assert_eq!(
        server.groups["desk"].members[0].stage,
        MemberStage::Detaching
    );
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-member-unbound-cancelled","request":root.request,
            "output":a.output,"member_request":a.ticket.request,"member_connection":a.ticket.connection}),
    )
    .unwrap();
    fixture.poll();
    let candidate = &fixture.server().group_candidates["desk"];
    assert_eq!(candidate.candidate_phase, Some(CandidatePhase::Activating));
    assert_eq!(candidate.members[0].stage, MemberStage::CancelledUnbound);
    assert_eq!(candidate.members[1].stage, MemberStage::Submitted);
    fixture.present(1, 0);
    fixture.present(1, 1);
    fixture.poll();
    assert_eq!(
        fixture.server().group_candidates["desk"].candidate_phase,
        Some(CandidatePhase::RetiringOld)
    );
    fixture.retire_running();
    fixture.poll_until("B committed with its original ticket", |server| {
        server.output_owners_invariant().unwrap();
        server.groups.get("desk").is_some_and(|group| {
            group.worker.ticket == root && group.members[1].stage == MemberStage::Active
        })
    });

    let server = fixture.server();
    server.settle_transactions();
    assert_eq!(server.groups["desk"].worker.owned.id(), pid);
    assert!(matches!(server.owners("B").showing,
        Some(Owner::Member { slot: GroupSlot::Running, address, .. }) if address.ticket == b_ticket));
    assert_eq!(
        server.state.outputs["B"]
            .confirmed
            .as_ref()
            .unwrap()
            .project,
        project
    );
    assert_transactions(
        server,
        &[
            ("A", accepted, Failed, Some(Superseded)),
            ("B", accepted, Committed, None),
        ],
    );
    assert!(server.events.iter().any(|event| matches!(
        event, Event::Transaction {
            output, revision, phase: Failed, code: Some(Superseded),
            message: Some(message), applied: None,
        } if output == "A" && *revision == accepted
            && message == &format!("superseded by a newer change (revision {stop_revision})")
    )));
}

fn install_candidate_clock(fixture: &mut MbbFixture) -> std::os::unix::net::UnixDatagram {
    use crate::managed_audio::ipc::{Identity, Writer};

    let candidate = fixture.server().group_candidates.get_mut("desk").unwrap();
    candidate.endpoint = "0123456789abcdef0123456789abcdef".into();
    let identity = Identity::new(candidate.worker.ticket.request, &candidate.endpoint).unwrap();
    let (clock, receiver) = Writer::pair(identity).unwrap();
    candidate.clock = Some(clock);
    receiver
}

#[cfg(target_os = "linux")]
// не запускался
#[test]
fn a_superseded_candidate_profile_cannot_reserve_the_sound_for_its_successor() {
    use crate::managed_audio::Output;
    use crate::manager_runtime::controller_audio::Slot;

    let mut fixture = MbbFixture::new();
    let superseded = fixture.candidate;
    let running = fixture.running;
    candidate_saved(&mut fixture);
    let _renderer_clock = install_candidate_clock(&mut fixture);
    let project = fixture.server().groups["desk"].owner.project.clone();
    let owner = fixture.server().group_candidates["desk"].owner.clone();
    fixture.server().set_test_volume(&owner, 50, false);
    let (actor, _events, commands) = Output::cpu_channel();
    fixture.server().audio.insert(
        RESTART_KEY.into(),
        Slot::test_live(actor, &project, None, running),
    );

    let successor = fixture.runtime.base.scene_assignment("D").project;
    apply_project(fixture.server(), &successor).expect("the successor was accepted");
    assert!(fixture.server().group_candidates["desk"].stopping);
    assert!(fixture.server().group_audio_replaceable(RESTART_KEY));
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-profile-prepared","request":superseded}),
    )
    .unwrap();
    fixture.server().poll_groups().unwrap();

    let server = fixture.server();
    assert_eq!(server.desired["B"].project, successor);
    assert!(
        server.group_audio_replaceable(RESTART_KEY),
        "the successor can prepare its sound"
    );
    assert!(!server.generation_audio_held(RESTART_KEY, superseded));
    assert_eq!(
        server.audio[RESTART_KEY].test_view(),
        ("Live".into(), running, running, false)
    );
    assert!(commands.try_recv().is_err());
    assert_eq!(
        server.group_candidates["desk"].worker.stage,
        Stage::Retiring
    );
}

// не запускался
#[test]
fn removing_a_showing_candidate_member_during_retiring_old_keeps_it_removed() {
    assert_removal_through_candidate_commit(CandidatePhase::RetiringOld);
}

// не запускался
#[test]
fn removing_a_showing_candidate_member_during_confirming_keeps_it_removed() {
    assert_removal_through_candidate_commit(CandidatePhase::Confirming);
}

fn assert_removal_through_candidate_commit(phase: CandidatePhase) {
    use crate::managed_audio::Output;
    use crate::manager_runtime::controller_audio::Slot;

    let mut fixture = MbbFixture::new();
    let project = fixture.arm();
    fixture
        .server()
        .owe_transactions(&["A", "B"].map(String::from).into());
    fixture.present_all();
    received_commands(&mut fixture.runtime.peer);
    let root = fixture.candidate;
    let (_actor_events, _actor_commands, _renderer_clock) = if phase == CandidatePhase::Confirming {
        // The old root can finish while a live audio slot keeps the
        // candidate's clock preparation pending in Confirming.
        let clock = install_candidate_clock(&mut fixture);
        let (actor, events, commands) = Output::cpu_channel();
        fixture.server().audio.insert(
            RESTART_KEY.into(),
            Slot::test_live(actor, &project, None, root),
        );
        fixture.retire_running();
        fixture.poll_until("candidate waiting in Confirming", |server| {
            server.group_candidates["desk"].candidate_phase == Some(CandidatePhase::Confirming)
        });
        (Some(events), Some(commands), Some(clock))
    } else {
        (None, None, None)
    };
    let server = fixture.server();
    assert_eq!(server.group_candidates["desk"].candidate_phase, Some(phase));
    let b_ticket = server.group_candidates["desk"].members[1]
        .expected
        .address
        .ticket;
    let reply = run_accepted(
        server,
        Request::RemoveAssignment {
            outputs: OutputSet::new(vec!["A".into()]).unwrap(),
        },
    )
    .unwrap();
    assert!(matches!(
        reply,
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    assert!(!server.desired.contains_key("A"));
    assert!(server.state.outputs["A"].confirmed.is_none());
    assert_eq!(
        server.group_candidates["desk"].members[0].stage,
        MemberStage::Detaching
    );
    assert!(server.state.outputs["A"].candidate.is_none());
    acknowledge_candidate_detach(&mut fixture, 0);
    if phase == CandidatePhase::RetiringOld {
        fixture.retire_running();
    } else {
        // Release the synthetic audio wait so promotion can proceed.
        let server = fixture.server();
        server.audio.remove(RESTART_KEY);
        server
            .group_candidates
            .get_mut("desk")
            .unwrap()
            .clock
            .take();
    }
    fixture.poll_until("B committed after removing A", |server| {
        server.output_owners_invariant().unwrap();
        server.groups.get("desk").is_some_and(|group| {
            group.worker.ticket.request == root && group.members[1].stage == MemberStage::Active
        })
    });
    let server = fixture.server();
    assert_eq!(
        server.state.outputs["B"]
            .confirmed
            .as_ref()
            .unwrap()
            .project,
        project
    );
    assert!(matches!(server.owners("B").showing,
        Some(Owner::Member { address, .. }) if address.ticket == b_ticket));
    assert!(!server.desired.contains_key("A"));
    assert!(server.state.outputs["A"].confirmed.is_none());
    assert!(server.owners("A").showing.is_none());
}

// не запускался
#[test]
fn removing_showing_candidate_members_reports_only_the_failed_detach() {
    let mut fixture = MbbFixture::new();
    fixture.arm();
    let server = fixture.server();
    let previous = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    fixture.present_all();
    received_commands(&mut fixture.runtime.peer);

    seam::fail_next_member_stop("A");
    let server = fixture.server();
    let before_remove = server.revision;
    let reply = run_accepted(
        server,
        Request::RemoveAssignment {
            outputs: OutputSet::new(vec!["A".into(), "B".into()]).unwrap(),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted removal, got {reply:?}");
    };
    assert_eq!(revision, before_remove + 1);
    assert!(server.desired.is_empty());
    assert_eq!(
        server.group_candidates["desk"].members[1].stage,
        MemberStage::Detaching
    );
    server.output_owners_invariant().unwrap();
    assert_transactions(
        server,
        &[
            ("A", previous, Failed, Some(Superseded)),
            ("B", previous, Failed, Some(Superseded)),
            ("A", revision, Failed, Some(ActivationFailed)),
        ],
    );
    let command = receive(&mut fixture.runtime.peer, 4096).unwrap();
    assert_eq!(command["command"], "shared-stop-member");
    assert_eq!(command["output"], "B");
}

// не запускался
#[test]
fn stopping_every_showing_candidate_member_retires_its_root() {
    let mut fixture = MbbFixture::new();
    fixture.server().output_owners_invariant().unwrap();
    fixture.arm();
    let server = fixture.server();
    let accepted = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.output_owners_invariant().unwrap();
    fixture.present_all();
    fixture.server().output_owners_invariant().unwrap();
    received_commands(&mut fixture.runtime.peer);

    stop_members(fixture.server(), &["A", "B"]);
    assert!(!fixture.server().group_candidates["desk"].stopping);
    acknowledge_candidate_detach(&mut fixture, 0);
    fixture.poll();
    fixture.server().output_owners_invariant().unwrap();
    assert!(!fixture.server().group_candidates["desk"].stopping);
    acknowledge_candidate_detach(&mut fixture, 1);
    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    let candidate = &server.group_candidates["desk"];
    assert!(candidate.stopping && !candidate.crashed);
    assert!(
        candidate
            .members
            .iter()
            .all(|member| member.stage == MemberStage::Detached)
    );
    assert_eq!(
        receive(&mut fixture.runtime.peer, 4096).unwrap()["command"],
        "stop"
    );
    finish_stopped_candidate(&mut fixture);
    fixture.retire_running();
    let server = fixture.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    assert!(!server.groups.contains_key("desk"));
    assert!(!server.rejections.owes("A") && !server.rejections.owes("B"));
    assert_transactions(
        server,
        &[
            ("A", accepted, Failed, Some(Superseded)),
            ("B", accepted, Failed, Some(Superseded)),
        ],
    );
}

#[test]
fn a_resource_failure_retries_once_break_before_make() {
    let mut fixture = MbbFixture::new();
    candidate_saved(&mut fixture);
    let server = fixture.server();
    assert!(server.rejections.armed("A"));
    assert!(server.rejections.armed("B"));
    server.group_candidate_resource_failure("desk").unwrap();
    assert_eq!(seam::retirements().len(), 1);
    assert!(server.rejections.armed("A"), "no rejection yet");
    assert!(server.rejections.armed("B"), "no rejection yet");
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested),
        "the running generation retires first"
    );
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    assert_eq!(server.group_switch("desk"), GroupSwitch::BreakBeforeMake);
}

/// A Shared process planned in B, A order still rolls back when its new
/// wallpaper fails before the first frame. The failed events name both
/// outputs (decisions `manager/rollback-before-first-frame` and
/// `protocol/v2-without-groups`).
#[test]
fn a_shared_process_planned_out_of_name_order_rolls_back() {
    let mut fixture = running();
    fixture.base.low_memory();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    let mut reordered = server.desired_edit();
    reordered.groups[0].members = vec!["B".into(), "A".into()];
    server.set_desired(&reordered).unwrap();
    assert_eq!(planned_group(server, &["B", "A"]), "desk");
    let shown = server.desired.clone();
    apply_project(server, &other).expect("the new generation waits for the old one");
    let subject = Subject::Group(planned_group(server, &["A", "B"]));
    assert!(server.rejections.armed("A"));
    assert!(server.rejections.armed("B"));
    assert!(
        server
            .reject_assignment(&subject, RejectedCode::ActivationFailed, "test")
            .unwrap(),
        "the previous assignment is saved again"
    );
    assert_eq!(server.desired, shown);
    let failed: Vec<_> = server
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Failed,
                    ..
                }
            )
        })
        .cloned()
        .collect();
    let mut outputs = event_outputs(&failed);
    outputs.sort_unstable();
    assert_eq!(outputs, ["A", "B"], "{failed:?}");
}

/// Review B3 of train G: a candidate that cannot start (here its scope
/// registration is refused, as a failed root handshake on a live desk would
/// refuse it) falls back to break-before-make once: the running generation
/// retires and no further poll asks for a candidate again.
#[test]
fn a_candidate_that_does_not_start_falls_back_to_break_before_make_once() {
    let mut fixture = running();
    let other = fixture.base.scene_assignment("C").project;
    let server = &mut fixture.base.server;
    assert_eq!(server.group_switch("desk"), GroupSwitch::MakeBeforeBreak);
    apply_project(server, &other).expect("the new generation is owed");
    let id = planned_group(server, &["A", "B"]);
    assert_eq!(
        seam::starts(),
        std::slice::from_ref(&id),
        "one candidate start was asked"
    );
    assert!(
        !server.group_candidates.contains_key(&id),
        "the candidate did not start"
    );
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested),
        "the running generation retires: break-before-make"
    );
    assert!(server.launches().contains(&Launch::Group(id.clone())));
    for _ in 0..3 {
        server.launch_owed(false).unwrap();
    }
    assert_eq!(seam::starts(), [id], "no candidate is started again");
}
