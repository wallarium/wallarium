//! Review K6-3 (decision `shared/refusal-cache`): a make-before-break
//! candidate that refuses its content does not turn the switch into
//! break-before-make. The running generation keeps showing; each output's
//! separate process starts next to its running member and the member
//! detaches only at that process's first frame.
use super::*;
use crate::managed_audio::{Command as AudioCommand, CutReceipt, Event as AudioEvent, Output};
use crate::manager_runtime::WorkerStop;
use crate::manager_runtime::control::WireCache;
use crate::manager_runtime::controller_audio::Slot;
use crate::manager_runtime::group_runtime::output_owners::{GroupSlot, IndependentSlot, Owner};
use crate::manager_runtime::group_runtime::transitions::seam;
use crate::manager_runtime::tests::{
    Fixture, apply_request, outputs, prepare_independent_ticket, reply_before_poll, run_accepted,
    wait_for_cpu_worker_exit,
};
use std::io::Write as _;
use std::net::Shutdown;
use std::num::NonZeroU64;
use std::sync::mpsc::{Receiver, SyncSender};
use wlr_control::protocol::{
    Applied, Event, OutputSet, ProblemCode, RejectedCode, Reply, Request, ServerFrame,
    TransactionPhase,
};

/// The candidate root's `retired` receipt with the content refusal, then
/// its exit.
fn refuse_candidate(fixture: &mut MbbFixture) {
    let server = &mut fixture.runtime.base.server;
    let candidate = server.group_candidates.get_mut("desk").unwrap();
    let receipt = json!({"event":"retired","clean":true,"ok":false,
        "error":"content unfit for a Shared process: unknown/output-local authored uniform",
        "refusal":crate::manager_runtime::group_runtime::SHARED_CONTENT_REFUSAL,
        "request":candidate.worker.ticket.request,
        "connection":candidate.worker.ticket.connection});
    let mut line = serde_json::to_vec(&receipt).unwrap();
    line.push(b'\n');
    fixture.runtime.peer.write_all(&line).unwrap();
    kill_root(candidate);
}

/// The separate process of `name` as `launch_output` started it: a CPU
/// worker on the recorded ticket, still waiting for its output.
fn place_separate(fixture: &mut MbbFixture, name: &str, ticket: Ticket) -> UnixStream {
    let (worker, peer) = fixture.runtime.base.cpu_worker(name);
    install_separate(fixture, name, ticket, worker);
    peer
}

fn install_separate(fixture: &mut MbbFixture, name: &str, ticket: Ticket, mut worker: Worker) {
    worker.ticket = ticket;
    worker.sequence = 0;
    worker.stage = Stage::Waiting;
    fixture.server().candidates.insert(name.to_owned(), worker);
}

fn transactions(server: &Server, phase: TransactionPhase) -> Vec<String> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output, phase: p, ..
            } if *p == phase => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn assert_superseded(server: &Server, changes: &[(&str, u64)]) {
    let failures: Vec<_> = server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code,
                ..
            } => Some((output.as_str(), *revision, *code)),
            _ => None,
        })
        .collect();
    let expected: Vec<_> = changes
        .iter()
        .map(|&(output, revision)| (output, revision, Some(RejectedCode::Superseded)))
        .collect();
    assert_eq!(failures, expected);
}

/// The running member of `name` in the running generation.
fn running_member(server: &Server, name: &str) -> (MemberStage, bool) {
    let member = server.groups["desk"]
        .members
        .iter()
        .find(|member| member.expected.address.output == name)
        .unwrap();
    (member.stage, member.stop_requested)
}

#[test]
fn a_refused_candidate_keeps_the_old_picture_until_each_separate_process_presents() {
    seam::record_separate_starts();
    let mut fixture = MbbFixture::new();
    let running = fixture.running;
    fixture.arm();
    let names = ["A", "B"].map(String::from);
    fixture.server().owe_transactions(&names.clone().into());

    refuse_candidate(&mut fixture);
    fixture.poll();

    // Nothing failed and the old picture stays on both outputs.
    let server = fixture.server();
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    for name in &names {
        assert_eq!(
            running_member(server, name),
            (MemberStage::Active, false),
            "{name}: the running member keeps showing"
        );
        assert!(server.recovery_requirement(name).is_none());
    }
    // Each output's separate process starts next to it.
    let starts = seam::separate_starts();
    assert_eq!(
        starts
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>(),
        names.to_vec()
    );

    for (name, ticket) in starts {
        let mut peer = place_separate(&mut fixture, &name, ticket);
        let request = ticket.request;
        for event in [
            json!({"event":"configuring","request":request,"sequence":1}),
            json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        ] {
            send(&mut peer, &event).unwrap();
        }
        fixture.poll();
        // Prepared and activated, not yet presented: the old member shows.
        assert_eq!(
            running_member(fixture.server(), &name),
            (MemberStage::Active, false),
            "{name}: before the separate first frame"
        );
        send(
            &mut peer,
            &json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
        )
        .unwrap();
        fixture.poll();
        // Its first frame: now the running member detaches.
        assert!(running_member(fixture.server(), &name).1, "{name}");
        assert_eq!(fixture.server().candidates[&name].stage, Stage::RetiringOld);
        // The running root withdraws the member (the CPU fixture never
        // bound it: an unbound cancellation).
        let address = fixture.server().groups["desk"]
            .members
            .iter()
            .find(|member| member.expected.address.output == name)
            .unwrap()
            .expected
            .address
            .clone();
        send(
            &mut fixture.running_peer,
            &json!({"event":"shared-member-unbound-cancelled","request":running,
                "output":name,"member_request":address.ticket.request,
                "member_connection":address.ticket.connection}),
        )
        .unwrap();
        fixture.poll();
        // With its last member gone the running root stops. As the real one,
        // it reports its source and cleanup receipts before it exits; the
        // fixture child can exit as soon as it is stopped, so the receipts
        // must not wait for later polls.
        if fixture.server().groups["desk"].stopping {
            send(
                &mut fixture.running_peer,
                &json!({"event":"shared-source-retired","request":running,"clean":true}),
            )
            .unwrap();
            send(
                &mut fixture.running_peer,
                &json!({"event":"retired","request":running,"clean":true,"ok":true,"error":null}),
            )
            .unwrap();
        }
        assert_eq!(
            fixture.server().candidates[&name].stage,
            Stage::Confirming,
            "{name}: confirmed once the old member is gone"
        );
        send(
            &mut peer,
            &json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
        )
        .unwrap();
        fixture.poll();
        let server = fixture.server();
        assert!(server.active.contains_key(&name), "{name} runs separately");
        let output = &server.state.outputs[&name];
        assert!(server.launch_stop(&name).is_none() && output.pending.is_none());
        assert_eq!(output.confirmed.as_ref(), server.desired.get(&name));
        // The worker stays in `active`: the fixture reaps it.
        std::mem::forget(peer);
    }
    let server = fixture.server();
    let mut committed = transactions(server, TransactionPhase::Committed);
    committed.sort();
    assert_eq!(committed, names.to_vec(), "one committed per output");
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
}

#[test]
fn status_drops_the_separating_member_once_its_own_process_takes_over() {
    use super::super::topology_detach as detach;
    use wlr_control::protocol::ProcessKind;

    let mut fixture = MbbFixture::new();
    let (ticket, mut peer) = prepare_separate_a(&mut fixture);
    assert_eq!(detach::process(fixture.server(), "B").peers, ["A"]);

    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":0}),
    )
    .unwrap();
    fixture.poll();
    assert_eq!(
        running_member(fixture.server(), "A").0,
        MemberStage::Detaching
    );
    acknowledge_a_detach(&mut fixture);
    fixture.poll();
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":1}),
    )
    .unwrap();
    fixture.poll();

    let server = fixture.server();
    assert_eq!(running_member(server, "A").0, MemberStage::CancelledUnbound);
    assert_eq!(server.active["A"].ticket, ticket);
    let b = detach::process(server, "B");
    assert!(b.peers.is_empty(), "released A is no longer a peer: {b:?}");
    assert_eq!(b.kind, ProcessKind::Separate);
    assert_eq!(b.id.0, "shared:desk");
    let a = detach::process(server, "A");
    assert_eq!(a.kind, ProcessKind::Separate);
    assert_eq!(a.id.0, "output:A");
    assert!(a.peers.is_empty());
}

#[test]
fn a_refused_merge_releases_only_its_member_of_another_group() {
    use super::super::topology_detach as detach;
    use crate::manager_runtime::group_edit::GroupEntry;

    let mut fixture = detach::running();
    let mut recipe = fixture.base.assignment("C");
    let mut peer = detach::hand_in(&mut fixture, "A");
    let server = &mut fixture.base.server;
    let mut desired = server.desired_edit();
    desired.assignments.insert("C".into(), recipe.clone());
    recipe.output = "A".into();
    desired.assignments.insert("A".into(), recipe.clone());
    desired.groups = vec![
        GroupEntry {
            id: "desk".into(),
            members: vec!["B".into()],
        },
        GroupEntry {
            id: "merge".into(),
            members: vec!["A".into(), "C".into()],
        },
    ];
    server.set_desired(&desired).unwrap();
    server.enabled.insert("C".into());
    let before = detach::root(server);
    let revision = server.revision;
    let members = ["A", "C"].map(String::from);
    server.owe_transactions(&members.clone().into());

    server
        .group_candidate_refused_content("merge", &members, &recipe, "refused")
        .unwrap();

    assert!(server.candidates.contains_key("A"), "A starts separately");
    assert!(!detach::member(server, "A").stop_requested);
    assert!(server.launches().contains(&Launch::Output("C".into())));
    server.settle_transactions();
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert_eq!(server.rejections.owed("C"), Some(revision));
    assert!(transactions(server, TransactionPhase::Failed).is_empty());

    detach::first_frame(server, &mut peer, "A");
    assert!(detach::member(server, "A").stop_requested);
    detach::member_stopped(&mut fixture, "A");
    let server = &mut fixture.base.server;
    detach::confirm(server, &mut peer, "A");
    assert_eq!(detach::root(server), before, "B stays in the same root");
    assert!(!detach::member(server, "B").stop_requested);
    assert_eq!(transactions(server, TransactionPhase::Committed), ["A"]);
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
}

#[test]
fn a_refusal_also_replaces_members_showing_the_refused_recipe() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let names = ["A", "B"].map(String::from);
    let server = fixture.server();
    assert!(server.group_member_shows("A", &shown));
    let revision = server.revision;
    server.owe_transactions(&names.clone().into());

    server
        .group_candidate_refused_content("desk", &names, &shown, "refused")
        .unwrap();
    server.settle_transactions();

    for name in &names {
        assert!(server.launches().contains(&Launch::Output(name.clone())));
        assert_eq!(server.rejections.owed(name), Some(revision));
        assert!(!server.group_member_shows(name, &server.desired[name]));
    }
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
}

/// Review K6-4: the separate process of A fails before its first frame;
/// the rollback restores the assignment the running group member still
/// shows. The member keeps showing it from the same root (same pid), and no
/// new process starts for A, also when a launch of A is owed later: a group
/// member showing the wanted assignment counts as shown, like a running
/// independent worker.
#[test]
fn a_failed_separate_process_leaves_the_old_picture_without_a_new_process() {
    seam::record_separate_starts();
    let mut fixture = MbbFixture::new();
    let running = fixture.running;
    let pid = fixture.server().groups["desk"].worker.owned.id();
    let shown = running_assignment(fixture.server(), "A");
    fixture.arm();
    let names = ["A", "B"].map(String::from);
    let accepted = fixture.server().revision;
    fixture.server().owe_transactions(&names.clone().into());
    refuse_candidate(&mut fixture);
    fixture.poll();
    let starts = seam::separate_starts();
    assert_eq!(
        starts
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    let ticket = starts[0].1;
    let mut peer = place_separate(&mut fixture, "A", ticket);
    // B is also preparing independently. Its ticket must have a worker
    // behind it before A's rollback replans the other outputs.
    let _b_peer = place_separate(&mut fixture, "B", starts[1].1);
    for event in [
        json!({"event":"configuring","request":ticket.request,"sequence":1}),
        json!({"event":"prepared","request":ticket.request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
    ] {
        send(&mut peer, &event).unwrap();
    }
    fixture.poll();
    // Before its first frame, the separate process of A fails (its cleanup
    // acknowledged, so nothing of it needs `recover`).
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
            "error":"device lost"}),
    )
    .unwrap();
    let worker = fixture.server().candidates.get_mut("A").unwrap();
    worker.owned.force_stop_for_test();
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "separate worker did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    fixture.poll();
    let server = fixture.server();
    assert!(!server.candidates.contains_key("A"));
    assert_eq!(server.desired.get("A"), Some(&shown), "rolled back");
    assert_eq!(transactions(server, TransactionPhase::Failed), ["A"]);
    assert_eq!(planned_group(server, &["A"]), "desk");
    assert_eq!(server.candidates["B"].ticket, starts[1].1);
    assert_eq!(server.rejections.owed("B"), Some(accepted));

    // A launch of A owed later (a start, a recover) starts nothing new.
    fixture.poll();
    fixture.poll();
    let server = fixture.server();
    assert_eq!(
        seam::separate_starts(),
        starts,
        "no new separate process for A: {:?}",
        seam::separate_starts()
    );
    assert!(!server.candidates.contains_key("A") && !server.active.contains_key("A"));
    assert!(!server.launches().contains(&Launch::Output("A".into())));
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, running);
    assert_eq!(group.worker.owned.id(), pid, "the same root shows A");
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    assert!(server.recovery_requirement("A").is_none());
    std::mem::forget(peer);
}

/// Review K6-5: the separate process of A still prepares wallpaper B when
/// `set-assignment` puts A back on the wallpaper its running member shows.
/// The stale process retires before it could detach the member; the same
/// root (same pid) keeps showing A. The clean exit leaves scope and sound
/// to retire before the reselected assignment can commit.
#[test]
fn a_stale_separate_process_retires_when_the_output_goes_back_to_the_shown_assignment() {
    use crate::managed_audio::Output;
    use crate::manager_runtime::controller_audio::Slot;

    let mut fixture = MbbFixture::new();
    let running = fixture.running;
    let pid = fixture.server().groups["desk"].worker.owned.id();
    let shown = running_assignment(fixture.server(), "A");
    let member_ticket = running_member_ticket(fixture.server());
    let (mut release, gate) = UnixStream::pair().unwrap();
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture.runtime.base.cpu_worker_with_exit_gate("A", gate);
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    let scopes = fixture.runtime.base.root.join("scopes");
    fixture
        .server()
        .recovery
        .test_hold_removable_generation("A", ticket, &scopes);
    let scope_events = scopes.join(format!("worker-{}/cgroup.events", ticket.request));
    fs::write(&scope_events, b"populated 1\n").unwrap();
    let superseded = fixture.server().rejections.owed("A").unwrap();
    let revision = set_assignment_a(fixture.server(), shown.clone());

    // The stale process is stopping; its ticket left the candidate slot,
    // the member still shows A.
    let server = fixture.server();
    assert_eq!(server.candidates["A"].stage, Stage::Retiring);
    assert!(server.state.outputs["A"].candidate.is_none());
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    finish_stale_retirement_with(&mut fixture, ticket, &mut peer, || {
        release.write_all(b"x").unwrap();
    });
    let server = fixture.server();
    assert!(server.recovery.has_generation(ticket.request));
    assert!(
        server
            .quarantine
            .iter()
            .any(|worker| worker.ticket == ticket && worker.retirement_confirmed())
    );
    assert_member_ticket(server, member_ticket);
    assert!(server.group_member_shows("A", &shown));
    assert!(!server.launch_owed_for("A"));
    for _ in 0..2 {
        server.settle_transactions();
        assert_eq!(server.rejections.owed("A"), Some(revision));
        assert!(transaction_outcomes(server, revision).is_empty());
    }

    // Keep an actor for the exited request while its scope disappears.
    let (mut actor, _actor_events, _actor_commands) = Output::cpu_channel();
    actor.cpu_retirement(None);
    server.audio.insert(
        "A".into(),
        Slot::test_live(actor, &shown.project, None, ticket.request),
    );
    fs::write(scope_events, b"populated 0\n").unwrap();
    fixture.poll_until("the stale scope is gone", |server| {
        !server.recovery.has_generation(ticket.request)
    });

    let server = fixture.server();
    assert!(server.generation_audio_held("A", ticket.request));
    server.settle_transactions();
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert!(transaction_outcomes(server, revision).is_empty());
    server.stop_controller_audio("A");
    fixture.poll_until("the stale audio actor was released", |server| {
        !server.audio.contains_key("A")
    });

    let server = fixture.server();
    server.settle_transactions();
    server.settle_transactions();
    assert!(
        !server.active.contains_key("A"),
        "no separate process for A"
    );
    assert_eq!(seam::separate_starts().len(), 2, "no new separate start");
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, running);
    assert_eq!(group.worker.owned.id(), pid, "the same root shows A");
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    assert_member_ticket(server, member_ticket);
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&shown));
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(
        transaction_outcomes(server, revision),
        [("A", TransactionPhase::Committed, None)]
    );
    assert_eq!(
        committed_a(server),
        [revision],
        "one committed for A, of set-assignment A"
    );
    assert!(server.events.iter().any(|event| matches!(event, Event::Transaction {
        output, revision: settled, phase: TransactionPhase::Committed, applied: Some(Applied::Live), ..
    } if output == "A" && *settled == revision)));
    assert_superseded(server, &[("A", superseded)]);
    std::mem::forget(peer);
}

#[test]
fn a_first_frame_waits_for_the_displaced_scope_and_keeps_first_frame_attribution() {
    assert_first_frame_waits_for_displaced_scope(ScopeOutcome::Released);
}

#[test]
fn a_first_frame_waiting_for_a_stuck_scope_fails_once_at_its_cleanup_deadline() {
    assert_first_frame_waits_for_displaced_scope(ScopeOutcome::TimedOut);
}

#[test]
fn a_first_frame_commits_when_the_displaced_scope_empties_after_sigkill() {
    assert_first_frame_waits_for_displaced_scope(ScopeOutcome::Escalated);
}

#[test]
fn late_presentation_cleanup_preserves_a_newer_recovery_requirement() {
    assert_first_frame_waits_for_displaced_scope(ScopeOutcome::TimedOutThenOtherFailure);
}

#[test]
fn a_repeated_assignment_waiting_for_a_stuck_scope_has_its_own_cleanup_deadline() {
    assert_first_frame_waits_for_displaced_scope(ScopeOutcome::RepeatedThenTimedOut);
}

#[test]
fn shared_launch_expires_behind_the_retiring_root_of_the_same_id() {
    assert_shared_launch_expires_behind_retiring_root("desk");
}

#[test]
fn shared_launch_expires_behind_another_retiring_root_holding_its_outputs() {
    assert_shared_launch_expires_behind_retiring_root("replacement");
}

/// A Shared launch accepted while the root holding its outputs retires by
/// itself: every member of `desk` was asked to detach, the launch is owed
/// and the root's scope stays populated until the test empties it.
struct RetiringRootLaunch {
    fixture: MbbFixture,
    release: UnixStream,
    scopes: std::path::PathBuf,
    scope_events: std::path::PathBuf,
    running: u64,
    project: std::path::PathBuf,
    revision: u64,
}

fn accept_launch_behind_retiring_root(next_id: &str) -> RetiringRootLaunch {
    use crate::manager_runtime::topology::{PlannedProcess, TopologyPlan};

    let (release, gate) = UnixStream::pair().unwrap();
    let mut runtime = restart_fixture_with(RuntimeFixture::build_with_worker(
        wlr_content::ProjectKind::Scene,
        None,
        |base, name| base.cpu_worker_with_exit_gate(name, gate),
    ));
    let mut root = runtime.group.take().unwrap();
    let running = root.worker.ticket.request;
    run_members(&mut root);
    let scopes = runtime.base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let names = ["A", "B"];
    let server = &mut runtime.base.server;
    for name in names {
        let output = server.state.outputs.get_mut(name).unwrap();
        output.connection = crate::manager::Connection::Present;
        output.running = true;
    }
    server.recovery.test_capability(&scopes);
    server
        .recovery
        .test_hold_removable_generation(&root.owner.output, root.worker.ticket, &scopes);
    server.groups.insert("desk".into(), root);
    let running_peer = std::mem::replace(&mut runtime.peer, UnixStream::pair().unwrap().0);
    let mut fixture = MbbFixture {
        runtime,
        running_peer,
        running,
        candidate: 0,
    };
    let scope_events = scopes.join(format!("worker-{running}/cgroup.events"));
    fs::write(&scope_events, b"populated 1\n").unwrap();

    let project = fixture.runtime.base.scene_assignment("next").project;
    let next = names.map(|name| Assignment {
        project: project.clone(),
        ..fixture.server().desired[name].clone()
    });
    let id = next_id.to_owned();
    crate::manager_runtime::topology_apply::merge::seam::plan_with(move |assignments, _, _| {
        TopologyPlan::from_iter(vec![PlannedProcess::Shared {
            id: id.clone(),
            outputs: assignments.keys().cloned().collect(),
        }])
    });
    fixture.runtime.base.low_memory();

    let launch = Launch::Group(next_id.to_owned());
    let server = fixture.server();
    let reply = run_accepted(server, apply_request(&next, None, None)).unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted apply, got {reply:?}");
    };
    assert!(server.launches().contains(&launch));
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert!(server.group_candidates.is_empty());
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested)
    );
    assert!(server.output_held_by_group("A"));
    assert!(transaction_outcomes(server, revision).is_empty());
    RetiringRootLaunch {
        fixture,
        release,
        scopes,
        scope_events,
        running,
        project,
        revision,
    }
}

fn assert_shared_launch_expires_behind_retiring_root(next_id: &str) {
    let RetiringRootLaunch {
        mut fixture,
        mut release,
        scopes,
        scope_events,
        running,
        project,
        revision,
    } = accept_launch_behind_retiring_root(next_id);
    let names = ["A", "B"];
    let launch = Launch::Group(next_id.to_owned());
    let server = fixture.server();
    let deadline = server.groups["desk"].successor_deadline.unwrap();
    // The real stop still cannot make this fixture's root exit.
    server.groups.get_mut("desk").unwrap().stop().unwrap();
    server.poll().unwrap();
    assert_eq!(server.groups["desk"].successor_deadline, Some(deadline));

    // Keep the root and its populated scope held while crossing the deadline.
    server.groups.get_mut("desk").unwrap().successor_deadline =
        Some(Instant::now() - Duration::from_secs(1));
    server.poll().unwrap();
    let expected = names.map(|name| {
        (
            name,
            TransactionPhase::Failed,
            Some(RejectedCode::RecoveryRequired),
        )
    });
    assert_eq!(transaction_outcomes(server, revision), expected);
    assert!(
        server.launches().contains(&launch),
        "it waits for the proof"
    );
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert!(server.groups["desk"].worker.exit.is_none());
    assert!(server.recovery.has_generation(running));
    let status = server.wire_status(&mut WireCache::default());
    let failed = transaction_events(server);
    for name in names {
        assert_eq!(server.rejections.owed(name), None);
        assert_eq!(
            output_of(&status, name).stage,
            wlr_control::protocol::Stage::RecoveryRequired
        );
        assert_eq!(
            output_of(&status, name).recovery.as_ref().unwrap().code,
            ProblemCode::CleanupUnconfirmed
        );
    }

    fixture.withdraw_running();
    release.write_all(b"x").unwrap();
    fixture.poll_until("the old root was reaped", |server| {
        server.groups["desk"].worker.exit.is_some()
    });
    assert!(fixture.server().recovery.has_generation(running));
    let other_recovery = (next_id != "desk").then(|| {
        let problem = wlr_control::protocol::Problem::new(
            ProblemCode::AudioFailed,
            "another cleanup requirement",
        );
        fixture
            .server()
            .test_stop(
                "B",
                problem.code.clone(),
                problem.message.as_deref().unwrap(),
            )
            .unwrap();
        problem
    });
    let (root, _peer) = fixture
        .runtime
        .base
        .cpu_worker(&format!("@shared:{next_id}"));
    seam::hand_in_group_root(root, scopes);
    seam::record_separate_starts();
    fs::write(&scope_events, b"populated 0\n").unwrap();
    fixture.poll_until("the old scope was released", |server| {
        !server.recovery.has_generation(running)
    });
    let server = fixture.server();
    server.poll().unwrap();
    assert_eq!(transaction_events(server), failed);
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(server.launch_stop("B").cloned(), other_recovery);
    if other_recovery.is_none() {
        // Nothing else holds it back: it starts without `recover`.
        assert!(!server.launches().contains(&launch));
        let group = &server.groups[next_id];
        assert_ne!(group.worker.ticket.request, running);
        assert_eq!(group.specification.members.len(), names.len());
        return;
    }
    // The plan goes around the blocked B: A gets a process of its own.
    assert_eq!(server.desired_group_of("A"), None);
    let starts = seam::separate_starts();
    assert_eq!(
        starts.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        ["A"]
    );
    let root = server.directory.clone();
    server.recovery.test_capability(&root);
    let reply = run_accepted(server, Request::Recover { outputs: None }).unwrap();
    assert!(
        matches!(
            reply,
            ServerFrame::Result {
                reply: Reply::Accepted { .. },
                ..
            }
        ),
        "{reply:?}"
    );
    // `recover` brings B back into it.
    let planned = server.desired_edit();
    assert_eq!(planned.group_of("A").unwrap().members, names);
    for name in names {
        assert_eq!(server.desired[name].project, project);
        assert!(server.launch_owed_for(name));
    }
    assert_eq!(transaction_outcomes(server, revision), expected);
}

/// A root retiring by itself and silent to its member detach is stopped at
/// the detach deadline and killed after its stop grace. The launch waiting
/// for it must outlast that path: once the scope empties in time, the new
/// generation starts and commits without `recover`.
#[test]
fn shared_launch_waits_out_the_detach_stop_and_kill_of_a_silent_retiring_root() {
    let RetiringRootLaunch {
        mut fixture,
        mut release,
        scopes,
        scope_events,
        running,
        project,
        revision,
    } = accept_launch_behind_retiring_root("replacement");
    let names = ["A", "B"];
    let launch = Launch::Group("replacement".into());
    let server = fixture.server();
    let root = &server.groups["desk"];
    assert!(!root.stopping, "the root retires by itself");
    let detach_by = root
        .members
        .iter()
        .map(|member| {
            assert_eq!(member.stage, MemberStage::Detaching);
            member.deadline.unwrap()
        })
        .max()
        .unwrap();
    let deadline = root.successor_deadline.unwrap();
    assert!(
        deadline >= detach_by + WORKER_STOP_GRACE + WORKER_KILL_RETRY_DELAY + ESCALATION_REAP,
        "the launch deadline ends before the root's SIGKILL path"
    );

    // The root never confirms the detach: its members' deadlines pass and
    // the manager stops the root itself.
    for member in &mut server.groups.get_mut("desk").unwrap().members {
        member.deadline = Some(Instant::now() - Duration::from_millis(1));
    }
    server.poll().unwrap();
    let root = &server.groups["desk"];
    assert!(root.stopping, "the manager stopped the silent root");
    assert!(root.members.iter().any(|member| member.detach_overdue()));
    assert_eq!(root.successor_deadline, Some(deadline));
    assert!(server.launches().contains(&launch));
    assert!(transaction_outcomes(server, revision).is_empty());

    // SIGKILL takes the root and its scope empties before the deadline.
    let (root, mut peer) = fixture.runtime.base.cpu_worker("@shared:replacement");
    seam::hand_in_group_root(root, scopes);
    release.write_all(b"x").unwrap();
    poll_past_unclean_root(&mut fixture, "the old root was reaped", |server| {
        server.groups["desk"].worker.exit.is_some()
    });
    fs::write(&scope_events, b"populated 0\n").unwrap();
    poll_past_unclean_root(&mut fixture, "the new generation started", |server| {
        !server.recovery.has_generation(running) && server.groups.contains_key("replacement")
    });
    let server = fixture.server();
    assert!(Instant::now() < deadline);
    assert!(!server.launches().contains(&launch));
    assert!(transaction_outcomes(server, revision).is_empty());
    for name in names {
        assert!(server.recovery_requirement(name).is_none(), "{name}");
    }
    let root = server.groups["replacement"].worker.ticket;
    assert_ne!(root.request, running);
    for member in &server.groups["replacement"].specification.members {
        assert_eq!(member.project, project);
    }
    prepare_group_frames(&mut fixture, "replacement", root, &mut peer);
    present_group_frames(&mut fixture, "replacement", root, 0, &mut peer);
    present_group_frames(&mut fixture, "replacement", root, 1, &mut peer);
    let server = fixture.server();
    server.settle_transactions();
    let mut outcomes = transaction_outcomes(server, revision);
    outcomes.sort_unstable_by_key(|event| event.0);
    assert_eq!(
        outcomes,
        names.map(|name| (name, TransactionPhase::Committed, None))
    );
}

/// Polls until `done` holds while a killed root is still held. The root
/// sent no receipts, so each poll reports its unclean retirement as the
/// loop's error until the scope proof; any other poll error fails the test.
fn poll_past_unclean_root(fixture: &mut MbbFixture, what: &str, done: impl Fn(&Server) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Err(error) = fixture.server().poll() {
            let error = format!("{error:#}");
            assert!(
                error.contains("group process closed without actual source/cleanup receipts"),
                "{what}: {error}"
            );
        }
        if done(fixture.server()) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// At the launch deadline the retiring root records `cleanup-unconfirmed`
/// only on the outputs it still holds. A member that already detached gave
/// its output back; the root's stuck cleanup does not decide its fate.
#[test]
fn shared_launch_expiry_spares_the_output_of_an_already_detached_member() {
    let RetiringRootLaunch {
        mut fixture,
        release: _release,
        running,
        revision,
        ..
    } = accept_launch_behind_retiring_root("replacement");
    acknowledge_a_detach(&mut fixture);
    fixture.poll();
    let server = fixture.server();
    assert_eq!(
        running_member(server, "A"),
        (MemberStage::CancelledUnbound, true)
    );
    assert!(!server.output_held_by_group("A"));
    assert!(server.output_held_by_group("B"));
    assert!(server.recovery_requirement("A").is_none());
    assert!(
        server
            .launches()
            .contains(&Launch::Group("replacement".into()))
    );

    // Keep the root and its populated scope held while crossing the deadline.
    server.groups.get_mut("desk").unwrap().successor_deadline =
        Some(Instant::now() - Duration::from_secs(1));
    server.poll().unwrap();
    assert!(transaction_outcomes(server, revision).contains(&(
        "B",
        TransactionPhase::Failed,
        Some(RejectedCode::RecoveryRequired)
    )));
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert!(server.recovery.has_generation(running));
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(
        server
            .recovery_requirement("B")
            .map(|problem| &problem.code),
        Some(&ProblemCode::CleanupUnconfirmed)
    );
    // A may still name the failed Shared launch it belongs to, but not the
    // old root's stuck cleanup.
    let status = server.wire_status(&mut WireCache::default());
    assert_ne!(
        output_of(&status, "A")
            .recovery
            .as_ref()
            .map(|problem| &problem.code),
        Some(&ProblemCode::CleanupUnconfirmed)
    );
    assert_eq!(
        output_of(&status, "B").recovery.as_ref().unwrap().code,
        ProblemCode::CleanupUnconfirmed
    );
}

#[test]
fn shared_handoff_fails_once_while_the_reaped_root_scope_is_still_held() {
    let mut fixture = MbbFixture::new();
    let next = fixture.arm();
    let old = fixture.running;
    let target = fixture.candidate;
    let scope_events = fixture
        .runtime
        .base
        .root
        .join(format!("scopes/worker-{old}/cgroup.events"));
    fs::write(&scope_events, b"populated 1\n").unwrap();
    let server = fixture.server();
    server.persist(None, true).unwrap();
    let revision = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    fixture.present_all();
    fixture.withdraw_running();
    fixture.poll_until("the old root was reaped", |server| {
        server.groups["desk"].worker.exit.is_some()
    });

    let server = fixture.server();
    assert!(server.recovery.has_generation(old));
    assert_eq!(server.groups["desk"].worker.ticket.request, old);
    assert_eq!(
        server.group_candidates["desk"].worker.ticket.request,
        target
    );
    assert!(transaction_outcomes(server, revision).is_empty());
    for name in ["A", "B"] {
        assert!(matches!(
            server.owners(name).showing,
            Some(Owner::Member {
                slot: GroupSlot::Candidate,
                ..
            })
        ));
        server
            .rejections
            .test_set_cleanup_deadline(name, Instant::now() - Duration::from_secs(1));
    }
    let expected = ["A", "B"].map(|name| {
        (
            name,
            TransactionPhase::Failed,
            Some(RejectedCode::RecoveryRequired),
        )
    });
    server.settle_transactions();
    assert_eq!(transaction_outcomes(server, revision), expected);
    assert!(server.recovery.has_generation(old));
    let status = server.wire_status(&mut WireCache::default());
    for name in ["A", "B"] {
        assert_eq!(
            output_of(&status, name).recovery.as_ref().unwrap().code,
            ProblemCode::CleanupUnconfirmed
        );
    }
    assert_eq!(
        server.group_candidates["desk"].candidate_phase,
        Some(CandidatePhase::RetiringOld)
    );

    fs::write(&scope_events, b"populated 0\n").unwrap();
    fixture.poll_until("the target group committed its members", |server| {
        server.groups.get("desk").is_some_and(|group| {
            group.worker.ticket.request == target
                && group.members.iter().all(|member| member.committed)
        })
    });
    let server = fixture.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    assert!(!server.recovery.has_generation(old));
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), None);
        assert!(server.recovery_requirement(name).is_none());
        assert_eq!(
            server.state.outputs[name]
                .confirmed
                .as_ref()
                .unwrap()
                .project,
            next
        );
    }
    assert_eq!(transaction_outcomes(server, revision), expected);
}

enum ScopeOutcome {
    Released,
    Escalated,
    TimedOut,
    TimedOutThenOtherFailure,
    RepeatedThenTimedOut,
}

fn assert_first_frame_waits_for_displaced_scope(outcome: ScopeOutcome) {
    let mut fixture = Fixture::new();
    let old = fixture.assignment("A");
    let next = Assignment {
        output: "A".into(),
        ..fixture.assignment("next")
    };
    fixture.install(vec![old]);
    let (mut release, gate) = UnixStream::pair().unwrap();
    let (mut worker, mut old_peer) = fixture.cpu_worker_with_exit_gate("A", gate);
    let (replacement, mut peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.state.outputs.get_mut("A").unwrap().running = true;
    worker.ticket = server.state.reserve_group_root().unwrap();
    let old_ticket = worker.ticket;
    server
        .recovery
        .test_hold_removable_generation("A", old_ticket, &fixture.root);
    let scope_events = fixture
        .root
        .join(format!("worker-{}/cgroup.events", old_ticket.request));
    fs::write(&scope_events, b"populated 1\n").unwrap();
    server.active.insert("A".into(), worker);
    // The test starts with a running owner and a durable runtime marker.
    server.persist(None, true).unwrap();
    seam::hand_in_output_candidate(replacement);
    let revision = set_assignment_a(server, next.clone());
    let ticket = server.candidates["A"].ticket;
    // The target has its own scope, which must stay held across commit.
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &fixture.root);
    let request = ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
    ] {
        send(&mut peer, &event).unwrap();
    }
    server.poll().unwrap();
    assert_eq!(server.candidates["A"].stage, Stage::RetiringOld);
    send(
        &mut old_peer,
        &json!({"event":"retired","request":old_ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    release.write_all(b"x").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.candidates["A"].stage != Stage::Confirming {
        assert!(Instant::now() < deadline, "the old worker did not retire");
        server.poll().unwrap();
        std::thread::yield_now();
    }
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
    )
    .unwrap();
    server.poll().unwrap();
    let cleanup_started = Instant::now();
    server.settle_transactions();
    assert_eq!(server.active["A"].ticket.request, request);
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&next));
    assert!(server.recovery.has_generation(old_ticket.request));
    assert!(server.quarantine.is_empty());
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert!(server.rejections.armed("A"));
    assert!(transaction_outcomes(server, revision).is_empty());

    let revision = if matches!(outcome, ScopeOutcome::RepeatedThenTimedOut) {
        server.persist(None, true).unwrap();
        server.owe_transactions(&["A".to_owned()].into());
        assert_superseded(server, &[("A", revision)]);
        server.settle_transactions();
        assert!(transaction_outcomes(server, server.revision).is_empty());
        server.revision
    } else {
        revision
    };
    let expire = !matches!(outcome, ScopeOutcome::Released | ScopeOutcome::Escalated);
    if expire {
        server
            .rejections
            .test_set_cleanup_deadline("A", Instant::now() - Duration::from_secs(1));
        server.settle_transactions();
        assert_eq!(server.rejections.owed("A"), None);
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
        let status = server.wire_status(&mut WireCache::default());
        assert_eq!(
            output_of(&status, "A").recovery.as_ref().unwrap().code,
            ProblemCode::CleanupUnconfirmed
        );
        assert!(server.recovery.has_generation(old_ticket.request));
        assert_eq!(server.active["A"].ticket.request, request);
    }

    let other_failure = matches!(outcome, ScopeOutcome::TimedOutThenOtherFailure);
    if other_failure {
        server
            .test_stop("A", ProblemCode::AudioFailed, "showing worker audio failed")
            .unwrap();
    }
    let after_stop_window = cleanup_started + WORKER_STOP_GRACE + Duration::from_secs(1);
    if matches!(outcome, ScopeOutcome::Escalated) {
        server.poll_owned_recovery_at(after_stop_window).unwrap();
        assert_eq!(
            fs::read(scope_events.with_file_name("cgroup.kill")).unwrap(),
            b"1"
        );
        assert!(server.recovery.has_generation(old_ticket.request));
        server.settle_transactions_at(after_stop_window);
        assert!(transaction_outcomes(server, revision).is_empty());
    }
    fs::write(scope_events, b"populated 0\n").unwrap();
    server.poll().unwrap();
    assert!(!server.recovery.has_generation(old_ticket.request));
    assert!(server.recovery.has_generation(request));
    if matches!(outcome, ScopeOutcome::Escalated) {
        server.settle_transactions_at(after_stop_window + Duration::from_secs(1));
    } else {
        server.settle_transactions();
    }
    server.settle_transactions();
    assert_eq!(server.rejections.owed("A"), None);
    assert!(!server.rejections.armed("A"));
    if expire {
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
    } else {
        assert_first_frame_commit(server, revision, &["A"]);
    }
    let status = server.wire_status(&mut WireCache::default());
    assert_eq!(
        output_of(&status, "A")
            .recovery
            .as_ref()
            .map(|problem| &problem.code),
        other_failure.then_some(&ProblemCode::AudioFailed)
    );
    assert_eq!(server.active["A"].ticket.request, request);
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&next));
    server.output_owners_invariant().unwrap();
}

#[test]
fn stop_and_poll_errors_from_a_stale_separate_process_do_not_fail_the_new_assignment() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let member_ticket = running_member_ticket(fixture.server());
    let (mut release, gate) = UnixStream::pair().unwrap();
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture.runtime.base.cpu_worker_with_exit_gate("A", gate);
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    let superseded = fixture.server().rejections.owed("A").unwrap();

    // The Stop fails on a receipt for another request, drained before the
    // write; the worker's receipt side stays usable.
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request + 1,"clean":true}),
    )
    .unwrap();
    let revision = set_assignment_a(fixture.server(), shown.clone());
    let worker = fixture.server().candidates.get_mut("A").unwrap();
    assert_eq!(worker.stage, Stage::Retiring);
    assert!(
        worker.stop_error.is_some(),
        "Stop observed a foreign receipt"
    );
    // A later observation fails too, before reading the clean receipt.
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request + 1,"clean":true}),
    )
    .unwrap();
    fixture.poll();
    assert!(
        fixture.server().candidates["A"]
            .stop_failures
            .retirement_observation
            .is_some()
    );
    fixture.server().settle_transactions();
    assert!(committed_a(fixture.server()).is_empty());

    finish_stale_retirement_with(&mut fixture, ticket, &mut peer, || {
        release.write_all(&[1]).unwrap();
    });
    fixture.server().settle_transactions();
    fixture.server().settle_transactions();
    let server = fixture.server();
    assert_member_ticket(server, member_ticket);
    assert_eq!(server.desired.get("A"), Some(&shown));
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&shown));
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(committed_a(server), [revision]);
    assert_superseded(server, &[("A", superseded)]);
}

#[test]
fn detached_scope_proof_keeps_a_late_stop_observation_failure() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture.runtime.base.failing_worker("A");
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    let scopes = fixture.runtime.base.root.join("scopes");
    let server = fixture.server();
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &scopes);
    server.test_supersede("A");
    let scope_events = scopes.join(format!("worker-{}/cgroup.events", ticket.request));
    fs::write(&scope_events, b"populated 1\n").unwrap();
    let earlier = server.rejections.owed("A").unwrap();
    let revision = set_assignment_a(server, shown);
    let owner = running_member_ticket(server);
    let root_pid = server.groups["desk"].worker.owned.id();
    finish_stale_retirement(&mut fixture, ticket, &mut peer);
    let server = fixture.server();
    let held = server
        .quarantine
        .iter()
        .find(|worker| worker.ticket == ticket)
        .unwrap();
    assert_eq!(held.clean, Some(true));
    assert_eq!(held.exit.and_then(|exit| exit.code()), Some(3));
    assert!(!held.stop_failures.any());

    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request + 1,"clean":true,"ok":true}),
    )
    .unwrap();
    fs::write(&scope_events, b"populated 0\n").unwrap();
    server.poll_owned_recovery_saved().unwrap();
    server.settle_transactions();
    let failure = server.state.outputs["A"].last_failure.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::ProcessExited);
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["failures"]["A"], json!(failure));
    assert_eq!(server.groups["desk"].worker.owned.id(), root_pid);
    assert_member_ticket(server, owner);
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(
        server
            .quarantine
            .iter()
            .all(|worker| worker.ticket != ticket)
    );
    assert_eq!(
        transaction_outcomes(server, revision),
        [("A", TransactionPhase::Committed, None)]
    );
    assert_superseded(server, &[("A", earlier)]);
}

#[test]
fn an_unclean_stale_separate_exit_commits_the_showing_assignment_after_scope_extinction() {
    assert_unclean_stale_cleanup_outcome(StaleScopeObservation::AfterQuarantine);
}

#[test]
fn stale_scope_extinction_preserves_the_showing_members_recovery_requirement() {
    assert_unclean_stale_cleanup_outcome(StaleScopeObservation::OwnerNeedsRecovery);
    assert_unclean_stale_cleanup_outcome(StaleScopeObservation::OwnerFailedFirst);
}

#[test]
fn scope_poll_releases_a_superseded_candidate_when_it_observes_extinction_first() {
    assert_unclean_stale_cleanup_outcome(StaleScopeObservation::BeforeWorkerPoll);
}

#[test]
fn a_candidate_reaped_during_stop_keeps_its_scope_deadline_without_a_stop_request() {
    assert_unclean_stale_cleanup_outcome(StaleScopeObservation::ReapedDuringStop);
}

enum StaleScopeObservation {
    AfterQuarantine,
    BeforeWorkerPoll,
    OwnerNeedsRecovery,
    OwnerFailedFirst,
    ReapedDuringStop,
}

fn assert_unclean_stale_cleanup_outcome(observation: StaleScopeObservation) {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let member_ticket = running_member_ticket(fixture.server());
    let root_pid = fixture.server().groups["desk"].worker.owned.id();
    // Model the showing member after its first-frame commit consumed the pending slot.
    let output = fixture.server().state.outputs.get_mut("A").unwrap();
    output.pending = None;
    output.running = true;
    output.connection = crate::manager::Connection::Present;

    let (ticket, peer) = prepare_separate_a(&mut fixture);
    let (name, other_ticket) = seam::separate_starts()[1].clone();
    let _other_peer = place_separate(&mut fixture, &name, other_ticket);
    let scopes = fixture.runtime.base.root.join("scopes");
    fixture
        .server()
        .recovery
        .test_hold_removable_generation("A", ticket, &scopes);
    let scope_events = scopes
        .join(format!("worker-{}", ticket.request))
        .join("cgroup.events");
    fs::write(&scope_events, b"populated 1\n").unwrap();

    let scope_first = matches!(observation, StaleScopeObservation::BeforeWorkerPoll);
    if scope_first {
        // Model a generation superseded by a rollback.
        fixture.server().test_supersede("A");
    }
    let reaped_during_stop = matches!(observation, StaleScopeObservation::ReapedDuringStop);
    if reaped_during_stop {
        peer.shutdown(Shutdown::Read).unwrap();
        let worker = fixture.server().candidates.get_mut("A").unwrap();
        worker.owned.force_kill().unwrap();
        wait_for_cpu_worker_exit(worker);
        // Let the stop drain observe the child's cached exit status.
        worker.exit = None;
    }
    let superseded = fixture.server().rejections.owed("A").unwrap();
    let revision = set_assignment_a(fixture.server(), shown.clone());
    let worker = fixture.server().candidates.get_mut("A").unwrap();
    assert_eq!(worker.stage, Stage::Retiring);
    if reaped_during_stop {
        assert!(worker.exit.is_some());
        assert!(worker.stop == crate::manager_runtime::WorkerStop::NotRequested);
        assert!(worker.deadline.is_some());
        assert!(worker.stop_error.is_none() && !worker.stop_failures.any());
    } else {
        wait_for_cpu_worker_exit(worker);
    }
    let owner_failure = matches!(observation, StaleScopeObservation::OwnerFailedFirst)
        .then(|| record_showing_member_cleanup_refusal(fixture.server(), member_ticket));
    if !scope_first {
        fixture.poll();
        let server = fixture.server();
        assert!(
            server
                .quarantine
                .iter()
                .any(|worker| worker.ticket == ticket)
        );
        assert!(server.recovery.has_generation(ticket.request));
        // Its scope still has until the deadline to prove the end.
        assert_eq!(
            server.recovery_requirement("A"),
            owner_failure.as_ref(),
            "only the owner's failure needs recover"
        );
        assert!(server.recovery.doubt(ticket.request).is_none());
        assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
        server.settle_transactions();
        assert!(transaction_outcomes(server, revision).is_empty());
        assert_superseded(server, &[("A", superseded)]);
    }

    let server = fixture.server();
    let owner_failure = if matches!(observation, StaleScopeObservation::OwnerNeedsRecovery) {
        Some(record_showing_member_cleanup_refusal(server, member_ticket))
    } else {
        owner_failure
    };
    let owner_requires_recovery = owner_failure.is_some();

    fs::write(&scope_events, b"populated 0\n").unwrap();
    if scope_first {
        server.poll_owned_recovery_saved().unwrap();
    } else {
        fixture.poll();
    }
    let server = fixture.server();
    server.settle_transactions();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    assert!(!server.candidates.contains_key("A"));
    assert!(
        server
            .quarantine
            .iter()
            .all(|worker| worker.ticket != ticket)
    );
    assert_eq!(server.recovery_requirement("A"), owner_failure.as_ref());
    assert_eq!(
        server.state.outputs["A"]
            .last_failure
            .as_ref()
            .map(|problem| &problem.code),
        match (owner_requires_recovery, scope_first) {
            (true, true) => Some(&ProblemCode::CleanupUnconfirmed),
            (false, true) => None,
            (_, false) => Some(&ProblemCode::ProcessExited),
        },
        "owner_requires_recovery={owner_requires_recovery} scope_first={scope_first}"
    );
    assert_eq!(server.desired.get("A"), Some(&shown));
    assert!(!server.recovery.has_generation(ticket.request));
    assert_eq!(server.groups["desk"].worker.owned.id(), root_pid);
    assert_eq!(running_member_ticket(server), member_ticket);
    assert_eq!(seam::separate_starts().len(), 2);
    assert_eq!(server.rejections.owed("A"), None);
    let expected = if owner_requires_recovery {
        (
            TransactionPhase::Failed,
            Some(RejectedCode::RecoveryRequired),
        )
    } else {
        (TransactionPhase::Committed, None)
    };
    assert_eq!(
        transaction_outcomes(server, revision),
        [("A", expected.0, expected.1)]
    );
    if !owner_requires_recovery {
        assert!(server.events.iter().any(|event| matches!(event,
            Event::Transaction { output, revision: committed, applied: Some(Applied::Live), .. }
                if output == "A" && *committed == revision
        )));
    }
    assert_eq!(
        transaction_outcomes(server, superseded),
        [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::Superseded)
        )]
    );
}

fn record_showing_member_cleanup_refusal(
    server: &mut Server,
    ticket: Ticket,
) -> wlr_control::protocol::Problem {
    let doubt = crate::manager_runtime::doubt::Doubt::new(
        ProblemCode::CleanupUnconfirmed,
        "showing member cleanup failed",
    )
    .needed_by("A");
    let root = server.groups["desk"].worker.ticket.request;
    *server.member_doubt_slot("A", root).unwrap() = Some(doubt.clone());
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .any(|member| member.expected.address.ticket == ticket && member.doubt.is_some())
    );
    doubt.problem
}

fn committed_a(server: &Server) -> Vec<u64> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase: TransactionPhase::Committed,
                revision,
                ..
            } if output == "A" => Some(*revision),
            _ => None,
        })
        .collect()
}

fn transaction_outcomes(
    server: &Server,
    revision: u64,
) -> Vec<(&str, TransactionPhase, Option<RejectedCode>)> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase,
                revision: event_revision,
                code,
                ..
            } if *event_revision == revision => Some((output.as_str(), *phase, *code)),
            _ => None,
        })
        .collect()
}

// не запускался
#[test]
fn a_failed_assignment_rolls_back_to_the_picture_reselected_during_preparation() {
    let mut fixture = Fixture::new();
    let shown = fixture.assignment("A");
    let second = Assignment {
        output: "A".into(),
        ..fixture.assignment("B")
    };
    let third = Assignment {
        output: "A".into(),
        ..fixture.assignment("C")
    };
    fixture.install(vec![shown.clone()]);
    let (mut active, _active_peer) = fixture.cpu_worker("A");
    let (second_worker, mut second_peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.state.outputs.get_mut("A").unwrap().running = true;
    let shown_ticket = server.state.reserve_group_root().unwrap();
    active.ticket = shown_ticket;
    server.active.insert("A".into(), active);
    let accept = |server: &mut Server, assignment: &Assignment| {
        let mut next = server.desired_edit();
        next.assignments.insert("A".into(), assignment.clone());
        server
            .commit_desired(
                &next,
                server.enabled.clone(),
                &Intent {
                    touched: ["A".to_owned()].into(),
                    again: BTreeSet::new(),
                    start: true,
                    asked: crate::manager_runtime::attempt::Asked::Edit,
                },
            )
            .unwrap();
        server.output_owners_invariant().unwrap();
        server.revision
    };

    seam::hand_in_output_candidate(second_worker);
    let displaced = accept(server, &second);
    assert_eq!(server.rejections.owed("A"), Some(displaced));
    let request = server.candidates["A"].ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
    ] {
        send(&mut second_peer, &event).unwrap();
    }
    server.poll().unwrap();
    assert_eq!(server.candidates["A"].stage, Stage::Prepared);

    let reselected = accept(server, &shown);
    assert_superseded(server, &[("A", displaced)]);
    assert_eq!(server.rejections.owed("A"), Some(reselected));
    assert_eq!(server.candidates["A"].stage, Stage::Retiring);
    send(
        &mut second_peer,
        &json!({"event":"retired","request":request,"clean":true,"ok":true}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.candidates.contains_key("A") {
        assert!(Instant::now() < deadline, "second worker did not retire");
        server.poll().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    server.launch_owed(false).unwrap();
    server.settle_transactions();
    assert_eq!(committed_a(server), [reselected]);
    assert_eq!(server.rejections.owed("A"), None);
    assert!(
        !server.rejections.armed("A"),
        "the live commit clears its fallback"
    );

    server.events = Default::default();
    let (third_worker, mut third_peer) = fixture.cpu_worker("A");
    seam::hand_in_output_candidate(third_worker);
    let server = &mut fixture.server;
    let accepted = accept(server, &third);
    let request = server.candidates["A"].ticket.request;
    send(
        &mut third_peer,
        &json!({"event":"retired","request":request,"clean":true,"ok":false,
            "error":"third wallpaper failed before first frame"}),
    )
    .unwrap();
    server.poll().unwrap();

    assert_eq!(server.desired.get("A"), Some(&shown));
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&shown));
    assert_eq!(server.active["A"].ticket, shown_ticket);
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["assignments"],
        json!([shown.value().unwrap()])
    );
    let rejected = server.rejections.wire("A").unwrap();
    assert_eq!(rejected.project, third.project.to_str().unwrap());
    assert!(rejected.revision > accepted);
    assert_eq!(transactions(server, TransactionPhase::Failed), ["A"]);
    assert!(server.events.iter().any(|event| matches!(event,
        Event::Transaction {
            output,
            phase: TransactionPhase::Failed,
            revision,
            code: Some(RejectedCode::ActivationFailed),
            ..
        } if output == "A" && *revision == rejected.revision
    )));
    assert_eq!(server.rejections.owed("A"), None);
    server.output_owners_invariant().unwrap();
}

/// A stopped assignment can be settled without ever showing a frame
/// (decision `manager/rollback-before-first-frame`).
#[test]
fn a_failed_apply_restores_the_saved_assignment_of_a_stopped_output() {
    let mut fixture = Fixture::new();
    let saved_assignment = fixture.assignment("A");
    let replacement = Assignment {
        output: "A".into(),
        ..fixture.assignment("B")
    };
    let (worker, mut peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let mut stopped = server.desired_edit();
    stopped
        .assignments
        .insert("A".into(), saved_assignment.clone());
    server
        .commit_desired(
            &stopped,
            BTreeSet::new(),
            &Intent {
                touched: ["A".to_owned()].into(),
                again: BTreeSet::new(),
                start: false,
                asked: crate::manager_runtime::attempt::Asked::Edit,
            },
        )
        .unwrap();
    assert!(!server.enabled.contains("A"));
    assert!(server.state.outputs["A"].confirmed.is_none());
    assert!(server.owners("A").preparing.is_none());
    assert_eq!(server.rejections.owed("A"), None);

    seam::hand_in_output_candidate(worker);
    let apply = apply_request(std::slice::from_ref(&replacement), None, None);
    let reply = run_accepted(server, apply).unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected an accepted apply, got {reply:?}");
    };
    assert_eq!(server.desired.get("A"), Some(&replacement));
    assert!(server.enabled.contains("A"));
    assert_eq!(server.rejections.owed("A"), Some(revision));

    let request = server.candidates["A"].ticket.request;
    send(
        &mut peer,
        &json!({"event":"retired","request":request,"clean":true,"ok":false,
            "error":"new wallpaper failed before its first frame"}),
    )
    .unwrap();
    server.poll().unwrap();

    assert_eq!(server.desired.get("A"), Some(&saved_assignment));
    assert!(!server.enabled.contains("A"));
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["assignments"],
        json!([saved_assignment.value().unwrap()])
    );
    assert_eq!(saved["enabled"], json!([]));
    let rollback = server.rejections.wire("A").unwrap().revision;
    assert!(rollback > revision);
    let events: Vec<_> = server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase,
                revision,
                code,
                ..
            } => Some((output.as_str(), *phase, *revision, *code)),
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        [(
            "A",
            TransactionPhase::Failed,
            rollback,
            Some(RejectedCode::ActivationFailed),
        )]
    );
    assert_eq!(server.rejections.owed("A"), None);
    server.output_owners_invariant().unwrap();
}

/// An enabled assignment awaiting explicit recovery is settled even without a
/// first frame (decision `manager/rollback-before-first-frame`).
#[test]
fn a_failed_apply_restores_the_enabled_assignment_waiting_for_recover() {
    use wlr_control::protocol::{Problem, ProblemCode, RestartState};

    const OLD_FAILURE: &str = "saved wallpaper failed and requires recover";
    const NEW_FAILURE: &str = "replacement failed before its first frame";
    let mut fixture = Fixture::new();
    let saved_assignment = fixture.assignment("A");
    let replacement = Assignment {
        output: "A".into(),
        ..fixture.assignment("B")
    };
    let (worker, mut peer) = fixture.failing_worker("A");
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let server = &mut fixture.server;
    server.recovery.test_capability(&scopes);
    let mut blocked = server.desired_edit();
    blocked
        .assignments
        .insert("A".into(), saved_assignment.clone());
    let outputs = BTreeSet::from(["A".to_owned()]);
    server
        .commit_desired(
            &blocked,
            outputs.clone(),
            &Intent {
                touched: outputs,
                again: BTreeSet::new(),
                start: false,
                asked: crate::manager_runtime::attempt::Asked::Edit,
            },
        )
        .unwrap();
    server.test_failed("A", Instant::now() - 2 * crate::restart_policy::RETRY_DELAY);
    server
        .test_stop("A", ProblemCode::RestartBlocked, OLD_FAILURE)
        .unwrap();
    let previous_problem = Problem::new(ProblemCode::RestartBlocked, OLD_FAILURE);
    let project = saved_assignment.project.display().to_string();
    let previous_restart = server.restart_status("A").unwrap();
    assert_eq!(previous_restart.project, project);
    assert_eq!(previous_restart.state, RestartState::Blocked);
    assert!(server.enabled.contains("A"));
    assert!(server.state.outputs["A"].confirmed.is_none());
    assert!(server.owners("A").showing.is_none() && server.owners("A").preparing.is_none());
    assert_eq!(server.rejections.owed("A"), None);

    seam::hand_in_output_candidate(worker);
    let reply = run_accepted(
        server,
        apply_request(std::slice::from_ref(&replacement), None, None),
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected an accepted apply, got {reply:?}");
    };
    assert_eq!(server.desired.get("A"), Some(&replacement));
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(server.rejections.owed("A"), Some(revision));
    let ticket = server.candidates["A"].ticket;
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &scopes);
    server.begin_tries(ticket.request, &["A".to_owned()]);
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
            "error":NEW_FAILURE}),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        server.poll().unwrap();
        assert!(!server.launch_owed_for("A"));
        if !server.recovery.has_generation(ticket.request) {
            break;
        }
        assert!(Instant::now() < deadline, "replacement did not retire");
        std::thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..3 {
        server.poll().unwrap();
        assert!(!server.candidates.contains_key("A"));
        assert!(!server.active.contains_key("A"));
        assert!(!server.launch_owed_for("A"));
    }
    server.output_owners_invariant().unwrap();

    assert_eq!(server.desired.get("A"), Some(&saved_assignment));
    assert!(server.enabled.contains("A"));
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["assignments"],
        json!([saved_assignment.value().unwrap()])
    );
    assert_eq!(saved["enabled"], json!(["A"]));
    assert_eq!(
        saved["failures"]["A"]["recovery_required"],
        json!(previous_problem)
    );
    let status = server.wire_status(&mut crate::manager_runtime::control::WireCache::default());
    let output = status
        .outputs
        .iter()
        .find(|output| output.name == "A")
        .unwrap();
    assert_eq!(output.stage, wlr_control::protocol::Stage::RecoveryRequired);
    assert!(output.enabled);
    assert!(output.confirmed.is_none());
    assert_eq!(output.recovery.as_ref(), Some(&previous_problem));
    assert_eq!(output.last_failure.as_ref(), Some(&previous_problem));
    assert_eq!(server.restart_status("A"), Some(previous_restart));
    let rejection = output.last_rejected.as_ref().unwrap();
    assert_eq!(rejection.project, replacement.project.display().to_string());
    assert_eq!(rejection.code, RejectedCode::ActivationFailed);
    assert_eq!(rejection.message, NEW_FAILURE);
    assert!(rejection.revision > revision);
    let events: Vec<_> = server
        .events
        .iter()
        .filter(|event| matches!(event, Event::Transaction { .. }))
        .collect();
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationFailed),
                message: Some(message),
                applied: None,
            }] if output == "A" && *revision == rejection.revision && message == NEW_FAILURE
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert!(!server.rejections.armed("A"));

    for request in [
        Request::Start { outputs: None },
        apply_request(std::slice::from_ref(&saved_assignment), None, None),
    ] {
        let error = run_accepted(server, request).unwrap_err();
        assert_eq!(
            crate::manager_runtime::control::error_code(&error, server.uncertain),
            wlr_control::protocol::ErrorCode::RecoveryRequired
        );
    }
    let (worker, _peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    seam::hand_in_output_candidate(worker);
    let reply = run_accepted(server, Request::Recover { outputs: None }).unwrap();
    assert!(matches!(
        reply,
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    assert!(server.recovery_requirement("A").is_none());
    assert!(!server.rejections.armed("A"));
    let ticket = server.candidates["A"].ticket;
    assert_eq!(
        server.candidate_assignment("A", ticket),
        Some(&saved_assignment)
    );
}

/// An edit is another recipe, not a new choice: a wallpaper that spent its tries
/// of the hour stays stopped, whatever else the accepted edit clears.
#[test]
fn an_edit_does_not_restart_a_wallpaper_that_spent_its_hour() {
    use crate::manager_runtime::attempt::Asked;

    for (asked, stays) in [(Asked::Edit, true), (Asked::Choice, false)] {
        let mut fixture = Fixture::new();
        let crashing = fixture.assignment("A");
        let edited = Assignment {
            fps: crashing.fps / 2,
            project: fixture.assignment("B").project,
            ..crashing.clone()
        };
        fixture.install(vec![crashing]);
        let scopes = fixture.root.join("scopes");
        fs::create_dir(&scopes).unwrap();
        seam::record_separate_starts();
        let server = &mut fixture.server;
        server.recovery.test_capability(&scopes);
        server.enabled.insert("A".into());
        let start = Instant::now();
        let minute = 2 * crate::restart_policy::STABLE_RUN;
        for failure in 1..=crate::restart_policy::MAX_WINDOW_FAILURES {
            let at = start + minute * u32::try_from(failure).unwrap();
            let attempts = server.attempts_of("A").unwrap();
            let number = attempts.number();
            attempts.observe(number, true, at - crate::restart_policy::STABLE_RUN);
            attempts.observe(number, true, at);
            server.test_failed("A", at);
            server
                .test_restart(at + crate::restart_policy::RETRY_DELAY)
                .unwrap();
        }
        server
            .test_stop("A", ProblemCode::RestartExhausted, "failed again")
            .unwrap();
        let mut next = server.desired_edit();
        next.assignments.insert("A".into(), edited);
        let touched = BTreeSet::from(["A".to_owned()]);
        let intent = Intent {
            touched: touched.clone(),
            again: BTreeSet::new(),
            start: true,
            asked,
        };
        server.commit_desired(&next, touched, &intent).unwrap();
        assert_eq!(server.launch_stop("A").is_some(), stays, "{asked:?}");
    }
}

#[test]
fn a_failed_shared_replacement_retires_without_unblocking_the_restored_assignment() {
    use wlr_control::protocol::{Problem, ProblemCode, Stage as WireStage};

    const OLD_FAILURE: &str = "saved wallpaper failed and requires recover";
    let mut fixture = Fixture::new();
    let saved = fixture.assignment("A");
    let peer = fixture.assignment("B");
    fs::write(
        peer.project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
    )
    .unwrap();
    let replacement = Assignment {
        output: "A".into(),
        ..peer.clone()
    };
    let assignments = [replacement.clone(), peer];
    let both = BTreeSet::from(["A".into(), "B".into()]);
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let server = &mut fixture.server;
    server.recovery.test_capability(&scopes);
    let mut blocked = server.desired_edit();
    blocked.assignments.insert("A".into(), saved.clone());
    // Its process is no matter here: the start is only recorded.
    seam::record_separate_starts();
    server
        .commit_desired(
            &blocked,
            BTreeSet::from(["A".into()]),
            &Intent {
                touched: BTreeSet::from(["A".into()]),
                again: BTreeSet::new(),
                start: false,
                asked: crate::manager_runtime::attempt::Asked::Edit,
            },
        )
        .unwrap();
    server.test_failed("A", Instant::now() - 2 * crate::restart_policy::RETRY_DELAY);
    server
        .test_stop("A", ProblemCode::RestartBlocked, OLD_FAILURE)
        .unwrap();

    let planned_assignments = assignments
        .iter()
        .map(|assignment| (assignment.output.clone(), assignment.clone()))
        .collect();
    let plan = server.planned_with(
        &planned_assignments,
        &both,
        server.desktop.manager(),
        &BTreeSet::from(["A".into()]),
    );
    let group = plan.group_of("A").expect("the two replacements are Shared");
    assert_eq!(group.members, ["A", "B"]);
    let id = group.id.clone();
    let (worker, mut root_peer) = fixture.failing_worker(&format!("@shared:{id}"));
    seam::hand_in_group_root(worker, scopes);
    let server = &mut fixture.server;
    let reply = run_accepted(server, apply_request(&assignments, None, None)).unwrap();
    assert!(matches!(
        reply,
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    assert_eq!(server.desired.get("A"), Some(&replacement));
    assert!(server.recovery_requirement("A").is_none());
    assert!(server.state.outputs["A"].pending.is_some());
    let group = server.groups.get_mut(&id).expect("Shared Y launched");
    let root = group.worker.ticket.request;
    assert!(server.recovery.has_generation(root));
    assert_eq!(group.worker.stage, Stage::Launched);
    assert!(!group.stopping);

    seam::assume_group_launches(true);
    seam::record_separate_starts();
    let launch_count = seam::launches().len();
    send(
        &mut root_peer,
        &json!({"event":"shared-source-retired","request":root,"clean":true}),
    )
    .unwrap();
    send(
        &mut root_peer,
        &json!({"event":"retired","request":root,"clean":true,"ok":false,
            "error":"Shared replacement failed before its first frame"}),
    )
    .unwrap();
    group.worker.owned.request_stop().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while server.groups.contains_key(&id) {
        server.poll().unwrap();
        assert!(Instant::now() < deadline, "Shared Y did not retire");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!server.recovery.has_generation(root));
    assert!(
        server
            .group_terminal
            .iter()
            .any(|record| record.generation == root)
    );
    // A's binding was released by the retired root as well as its scope.
    assert_eq!(
        server.state.outputs["A"].connection,
        crate::manager::Connection::Absent
    );

    let previous_problem = Problem::new(ProblemCode::RestartBlocked, OLD_FAILURE);
    for _ in 0..3 {
        server.poll().unwrap();
        assert_eq!(server.desired.get("A"), Some(&saved));
        assert!(server.enabled.contains("A"));
        let a = &server.state.outputs["A"];
        assert_eq!(server.launch_stop("A"), Some(&previous_problem));
        assert_eq!(a.last_failure.as_ref(), Some(&previous_problem));
        assert!(a.pending.is_none() && a.candidate.is_none() && !a.running);
        assert!(!server.candidates.contains_key("A"));
        assert!(!server.active.contains_key("A"));
        assert!(!server.launch_owed_for("A"));
        assert!(server.desired_group_of("A").is_none());
        assert!(!server.output_held_by_group("A"));
        assert!(seam::separate_starts().iter().all(|(name, _)| name != "A"));
        assert_eq!(seam::launches().len(), launch_count);
    }
    let status = server.wire_status(&mut crate::manager_runtime::control::WireCache::default());
    let output = status
        .outputs
        .iter()
        .find(|output| output.name == "A")
        .unwrap();
    assert_eq!(output.stage, WireStage::RecoveryRequired);
    assert!(output.enabled);
    assert_eq!(output.recovery.as_ref(), Some(&previous_problem));
    let rejection = output
        .last_rejected
        .as_ref()
        .expect("Shared Y was rejected");
    assert_eq!(rejection.code, RejectedCode::ActivationFailed);
    assert_eq!(rejection.project, replacement.project.display().to_string());
    server.output_owners_invariant().unwrap();
}

// не запускался
#[test]
fn a_superseded_independent_candidate_cannot_reject_a_reconciled_assignment() {
    assert_superseded_independent_candidate(set_assignment_a);
}

// не запускался
#[test]
fn set_assignment_replaces_an_independent_candidate_before_its_first_frame() {
    assert_superseded_independent_candidate(|server, assignment| {
        accept_assignment(server, &assignment)
    });
}

#[test]
fn accepted_assignment_does_not_wait_for_the_full_socket_of_a_superseded_worker() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = Assignment {
        output: "A".into(),
        ..fixture.assignment("B")
    };
    let c = Assignment {
        output: "A".into(),
        ..fixture.assignment("C")
    };
    fixture.install(vec![a]);
    let (worker, mut peer) = fixture.hung_worker("A");
    seam::hand_in_output_candidate(worker);
    let server = &mut fixture.server;
    let revision_b = accept_assignment(server, &b);
    let worker = &server.candidates["A"];
    let (ticket, pid) = (worker.ticket, worker.owned.id());
    let mut socket = &worker.stream;
    let mut filled = 0;
    // End with single bytes so even a short stop frame has no room.
    for data in [&[0; 4096][..], &[0][..]] {
        loop {
            match socket.write(data) {
                Ok(count) => {
                    assert!(count > 0);
                    filled += count;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("filling the candidate socket: {error}"),
            }
        }
    }
    assert!(filled > 0);

    let request = Request::set_assignment(c.to_wire()).unwrap();
    let started = Instant::now();
    let reply = reply_before_poll(server, request).unwrap();
    // The peer never reads, so a wait for the socket lasts the whole limit of a
    // worker command.
    assert!(started.elapsed() < Duration::from_secs(5));
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted set-assignment, got {reply:?}");
    };
    assert!(revision > revision_b);
    assert_superseded(server, &[("A", revision_b)]);
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert_eq!(server.desired["A"], c);
    assert!(server.candidate_assignment("A", ticket).is_none());
    assert!(!matches!(
        server.owners("A").preparing,
        Some(Owner::Independent { ticket: owner, .. }) if owner == ticket
    ));
    assert_eq!(server.candidates["A"].owned.id(), pid);
    assert_eq!(server.candidates["A"].stop, WorkerStop::NotRequested);
    server.output_owners_invariant().unwrap();

    std::io::Read::read_exact(&mut peer, &mut vec![0; filled]).unwrap();
    server.poll().unwrap();
    let worker = &server.candidates["A"];
    assert_eq!((worker.ticket, worker.owned.id()), (ticket, pid));
    assert!(matches!(worker.stop, WorkerStop::Requested { .. }));
    assert!(worker.stop_error.is_none());
    let stop = receive(&mut peer, 4096).unwrap();
    assert_eq!(stop["command"], "stop");
    assert_superseded(server, &[("A", revision_b)]);
    assert_eq!(server.rejections.owed("A"), Some(revision));
    server.output_owners_invariant().unwrap();

    // The hung child also ignores SIGTERM. Expire the original stop grace.
    server.candidates.get_mut("A").unwrap().stop = WorkerStop::Requested {
        kill_at: Instant::now() - Duration::from_secs(1),
    };
    server.poll().unwrap();
    let worker = &server.candidates["A"];
    assert_eq!((worker.ticket, worker.owned.id()), (ticket, pid));
    assert_eq!(worker.stop, WorkerStop::Escalated);
    assert_superseded(server, &[("A", revision_b)]);
    assert_eq!(server.rejections.owed("A"), Some(revision));
    server.output_owners_invariant().unwrap();
}

#[test]
fn shared_merge_accepts_before_the_new_root_hellos() {
    assert_shared_root_hello_after_reply(false, false);
}

#[test]
fn shared_merge_hello_timeout_ends_each_owed_revision_once() {
    assert_shared_root_hello_after_reply(true, false);
}

#[test]
fn enabling_shared_processes_replies_before_starting_the_new_root() {
    assert_shared_root_hello_after_reply(false, true);
}

fn assert_shared_root_hello_after_reply(timed_out: bool, settings_change: bool) {
    let (runtime_peer, running_peer) = UnixStream::pair().unwrap();
    let mut fixture = MbbFixture {
        runtime: RuntimeFixture {
            base: Fixture::new(),
            group: None,
            peer: runtime_peer,
        },
        running_peer,
        running: 0,
        candidate: 0,
    };
    let base = &mut fixture.runtime.base;
    let a = base.scene_assignment("A");
    let b = if settings_change {
        Assignment {
            output: "B".into(),
            ..a.clone()
        }
    } else {
        base.scene_assignment("B")
    };
    base.install(vec![a.clone(), b.clone()]);
    let (mut a_worker, _a_peer) = base.cpu_worker("A");
    let (mut b_worker, _b_peer) = base.cpu_worker("B");
    let scopes = base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let server = &mut base.server;
    let mut settings = server.desktop.manager();
    settings.shared_processes = !settings_change;
    server.desktop.set_manager(settings).unwrap();
    server.recovery.test_capability(&scopes);
    for (name, worker) in [("A", &mut a_worker), ("B", &mut b_worker)] {
        worker.ticket = server.state.reserve_group_root().unwrap();
        let output = server.state.outputs.get_mut(name).unwrap();
        output.connection = crate::manager::Connection::Present;
        output.running = true;
        server.enabled.insert(name.into());
    }
    let a_ticket = a_worker.ticket;
    let a_pid = a_worker.owned.id();
    server.active.insert("A".into(), a_worker);
    server.active.insert("B".into(), b_worker);

    let next = Assignment {
        output: "A".into(),
        ..b.clone()
    };
    let desired = [("A".into(), next.clone()), ("B".into(), b)].into();
    settings.shared_processes = true;
    let plan = server.planned_with(&desired, &server.enabled, settings, &BTreeSet::new());
    let id = plan
        .group_of("A")
        .expect("the two outputs can merge")
        .id
        .clone();
    let key = format!("@shared:{id}");
    let (root_worker, mut root_peer) = base.hung_worker(&key);
    let root_pid = root_worker.owned.id();
    // The test can expire the handshake budget before polling.
    let deadline = if timed_out {
        Instant::now() - Duration::from_secs(1)
    } else {
        Instant::now() + WORKER_HANDSHAKE_LIMIT
    };
    seam::hand_in_group_root_with_hello(root_worker, scopes, Some(deadline));

    let request = if settings_change {
        Request::SetSettings {
            manager: wlr_control::protocol::ManagerSettings {
                shared_processes: Some(true),
                ..Default::default()
            },
        }
    } else {
        apply_request(&[next], None, None)
    };
    let server = &mut base.server;
    let reply = reply_before_poll(server, request).unwrap();
    let accepted = match reply {
        ServerFrame::Result {
            reply: Reply::Accepted { revision, .. },
            ..
        } if !settings_change => revision,
        ServerFrame::Result {
            reply: Reply::Status(status),
            ..
        } if settings_change => {
            assert!(status.settings.shared_processes_or_default());
            status.revision
        }
        other => panic!("expected successful command, got {other:?}"),
    };
    assert_eq!(server.revision, accepted);
    assert_eq!(server.desired_group_of("A").as_deref(), Some(id.as_str()));
    assert!(server.groups.is_empty() && server.group_candidates.is_empty());
    assert!(!server.recovery.has_output(&key));
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(accepted));
    }
    assert!(transaction_outcomes(server, accepted).is_empty());
    assert_active_ticket(server, a_ticket);
    server.output_owners_invariant().unwrap();

    if timed_out {
        server.poll().unwrap();
        assert!(server.groups.is_empty() && server.group_candidates.is_empty());
        assert!(!server.launches().contains(&Launch::Group(id.clone())));
        assert!(server.desired_group_of("B").is_none());
        assert_eq!(server.desired["A"], a);
        assert_eq!(server.active["A"].owned.id(), a_pid);
        assert_active_ticket(server, a_ticket);
        assert!(server.recovery.has_output(&key));
        let rollback = server.revision;
        assert!(rollback > accepted);
        let failed = |name| {
            [(
                name,
                TransactionPhase::Failed,
                Some(RejectedCode::ActivationTimeout),
            )]
        };
        assert_eq!(transaction_outcomes(server, rollback), failed("A"));
        assert_eq!(transaction_outcomes(server, accepted), failed("B"));
        for name in ["A", "B"] {
            assert_eq!(server.rejections.owed(name), None);
        }
        server.poll().unwrap();
        assert_eq!(transaction_outcomes(server, rollback), failed("A"));
        assert_eq!(transaction_outcomes(server, accepted), failed("B"));
    } else {
        send(
            &mut root_peer,
            &json!({
                "token": seam::TEST_GROUP_TOKEN,
                "pid": std::process::id(),
            }),
        )
        .unwrap();
        server.poll().unwrap();
        let group = &server.group_candidates[&id];
        let root = group.worker.ticket;
        assert_eq!(group.worker.owned.id(), root_pid);
        assert!(server.recovery.has_generation(root.request));
        assert_ne!(root, a_ticket);
        assert_active_ticket(server, a_ticket);
        assert_eq!(server.active["A"].owned.id(), a_pid);
        let address = group.members[0].expected.address.clone();
        send_member(
            &mut root_peer,
            root.request,
            &address,
            MemberEvent::VisualState {
                binding: binding(11),
                sequence: 1,
            },
        );
        server.poll().unwrap();
        assert_eq!(
            server.group_candidates[&id].members[0].stage,
            MemberStage::Preparing
        );
        assert_eq!(server.rejections.owed("A"), Some(accepted));
        assert!(transaction_outcomes(server, accepted).is_empty());
    }
    server.output_owners_invariant().unwrap();
}

fn assert_superseded_independent_candidate(accept: impl FnOnce(&mut Server, Assignment) -> u64) {
    let mut fixture = crate::manager_runtime::tests::Fixture::new();
    let shown = fixture.assignment("A");
    fixture.install(vec![shown]);
    let mut second = fixture.assignment("B");
    second.output = "A".into();
    let mut third = fixture.assignment("C");
    third.output = "A".into();
    let (worker, mut peer) = fixture.hung_worker("A");
    seam::hand_in_output_candidate(worker);

    let server = &mut fixture.server;
    let touched = [String::from("A")].into();
    let previous = server.desired_edit();
    server.enabled.insert("A".into());
    let enabled = server.enabled.clone();
    server.desired.insert("A".into(), second.clone());
    server.persist(None, true).unwrap();
    let second_revision = server.revision;
    server.arm_rejections(&previous, &enabled, &touched);
    server.owe_transactions(&touched);
    server.start_output_candidate(&second).unwrap();
    server.output_owners_invariant().unwrap();
    let request = server.candidates["A"].ticket.request;
    send(
        &mut peer,
        &json!({"event":"configuring","request":request,"sequence":1}),
    )
    .unwrap();
    send(
        &mut peer,
        &json!({"event":"prepared","request":request,"sequence":1,
        "width":1,"height":1,"rgba_bytes":4}),
    )
    .unwrap();
    server.poll().unwrap();
    server.output_owners_invariant().unwrap();
    let old = &server.candidates["A"];
    assert_eq!(old.stage, Stage::Prepared);
    let ticket = old.ticket;
    assert!(
        matches!(server.owners("A").preparing, Some(Owner::Independent {
        slot: IndependentSlot::Candidate, ticket: owner,
    }) if owner == ticket)
    );

    let (replacement, mut replacement_peer) = fixture.cpu_worker("A");
    seam::hand_in_output_candidate(replacement);
    let server = &mut fixture.server;
    let revision = accept(server, third.clone());
    server.output_owners_invariant().unwrap();
    assert!(revision > second_revision);
    assert!(server.owners("A").preparing.is_none());
    assert!(server.launch_owed_for("A"));
    assert_superseded(server, &[("A", second_revision)]);

    send(
        &mut peer,
        &json!({"event":"retired","request":request,"clean":true,"ok":false,
        "error":"device lost before first frame"}),
    )
    .unwrap();
    let worker = server.candidates.get_mut("A").unwrap();
    worker.owned.force_stop_for_test();
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "superseded worker did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    server.poll().unwrap();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.desired.get("A"), Some(&third));
    assert!(server.state.outputs["A"].last_failure.is_none());
    assert!(server.rejections.wire("A").is_none());
    let replacement = &server.candidates["A"];
    assert_ne!(replacement.ticket, ticket);
    assert_eq!(
        server.candidate_assignment("A", replacement.ticket),
        Some(&third)
    );
    assert_superseded(server, &[("A", second_revision)]);
    assert!(committed_a(server).is_empty());
    assert_eq!(server.rejections.owed("A"), Some(revision));

    let request = replacement.ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
    ] {
        send(&mut replacement_peer, &event).unwrap();
        server.poll().unwrap();
        server.output_owners_invariant().unwrap();
    }
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&third));
    assert_eq!(committed_a(server), [revision]);
    assert_superseded(server, &[("A", second_revision)]);
}

// не запускался
#[test]
fn an_independent_handoff_transfers_showing_before_the_old_worker_stops() {
    let mut fixture = crate::manager_runtime::tests::Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut old, _old_peer) = fixture.cpu_worker("A");
    let (mut candidate, _candidate_peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let old_ticket = server
        .state
        .begin(assignment.clone(), Instant::now())
        .unwrap();
    server.state.cancel_ticket("A", old_ticket).unwrap();
    let ticket = server.state.begin(assignment, Instant::now()).unwrap();
    old.ticket = old_ticket;
    old.stage = Stage::Active;
    candidate.ticket = ticket;
    candidate.stage = Stage::Prepared;
    server.active.insert("A".into(), old);
    server.candidates.insert("A".into(), candidate);
    server.enabled.insert("A".into());

    server.output_owners_invariant().unwrap();
    assert!(
        matches!(server.owners("A").showing, Some(Owner::Independent {
        slot: IndependentSlot::Active, ticket,
    }) if ticket == old_ticket)
    );
    for stage in [Stage::RetiringOld, Stage::Confirming] {
        server.candidates.get_mut("A").unwrap().stage = stage;
        server.output_owners_invariant().unwrap();
        assert_independent_candidate_shows(server, ticket);
        assert!(server.owners("A").preparing.is_none(), "{stage:?}");
    }
}

struct AudioHandoffFixture {
    mbb: MbbFixture,
    old_peer: UnixStream,
    candidate_peer: UnixStream,
    events: SyncSender<AudioEvent>,
    commands: Receiver<AudioCommand>,
    old_ticket: Ticket,
    ticket: Ticket,
    pid: u32,
    revision: u64,
    replacement: Assignment,
}

impl AudioHandoffFixture {
    fn new() -> Self {
        Self::with_candidate(false, Fixture::cpu_worker)
    }

    fn with_candidate(
        shared: bool,
        spawn_candidate: impl FnOnce(&mut Fixture, &str) -> (Worker, UnixStream),
    ) -> Self {
        let (runtime_peer, running_peer) = UnixStream::pair().unwrap();
        let mut fixture = Fixture::new();
        let shown = fixture.scene_assignment("A");
        let mut incoming = fixture.scene_assignment("incoming");
        incoming.output = "A".into();
        let provider = fixture.scene_assignment("B");
        let mut replacement = provider.clone();
        replacement.output = "A".into();
        fixture.install(if shared {
            vec![shown, provider]
        } else {
            vec![shown]
        });
        let (mut old, old_peer) = fixture.cpu_worker("A");
        let (mut candidate, candidate_peer) = spawn_candidate(&mut fixture, "A");
        let server = &mut fixture.server;
        server.enabled.insert("A".into());
        if shared {
            server.enabled.insert("B".into());
            server.state.outputs.get_mut("B").unwrap().connection =
                crate::manager::Connection::Present;
            let scopes = fixture.root.join("scopes");
            std::fs::create_dir(&scopes).unwrap();
            server.recovery.test_capability(&scopes);
            let (mut shows, peer) = fixture.cpu_worker("B");
            std::mem::forget(peer); // An open control channel, like a live worker.
            shows.ticket = fixture.server.state.reserve_group_root().unwrap();
            fixture.server.active.insert("B".into(), shows);
        }
        let server = &mut fixture.server;
        let old_ticket = server.state.reserve_group_root().unwrap();
        old.ticket = old_ticket;
        old.visual = VisualRecord::reported(binding(7), true);
        old.audio_hosted = true;
        server.active.insert("A".into(), old);

        let previous = server.desired_edit();
        let enabled = server.enabled.clone();
        let outputs = ["A".to_owned()].into();
        server.desired.insert("A".into(), incoming.clone());
        server.persist(None, true).unwrap();
        server.arm_rejections(&previous, &enabled, &outputs);
        server.owe_transactions(&outputs);
        let revision = server.revision;
        let ticket = prepare_independent_ticket(server, incoming.clone());
        candidate.ticket = ticket;
        candidate.transaction_revision = Some(revision);
        candidate.stage = Stage::Prepared;
        candidate.audio_hosted = true;
        let pid = candidate.owned.id();
        server.candidates.insert("A".into(), candidate);

        let (output, events, commands) = Output::cpu_channel();
        server.audio.insert(
            "A".into(),
            Slot::test_group_candidate(
                output,
                &incoming.project,
                old_ticket.request,
                ticket.request,
            ),
        );
        let request = NonZeroU64::new(ticket.request).unwrap();
        events.send(AudioEvent::CandidateReady(request)).unwrap();
        events.send(AudioEvent::ReserveReady(request)).unwrap();
        server.poll_controller_audio().unwrap();
        assert!(
            matches!(commands.try_recv().unwrap(), AudioCommand::RetireProducer(value) if value == request)
        );
        assert_eq!(server.candidates["A"].stage, Stage::AudioHandoff);
        server.candidates.get_mut("A").unwrap().deadline =
            Some(Instant::now() + Duration::from_secs(30));
        server.output_owners_invariant().unwrap();
        assert!(
            matches!(server.owners("A").showing, Some(Owner::Independent {
                slot: IndependentSlot::Active, ticket,
            }) if ticket == old_ticket)
        );
        assert!(
            matches!(server.owners("A").preparing, Some(Owner::Independent {
                slot: IndependentSlot::Candidate, ticket: owner,
            }) if owner == ticket)
        );

        Self {
            mbb: MbbFixture {
                runtime: RuntimeFixture {
                    base: fixture,
                    group: None,
                    peer: runtime_peer,
                },
                running_peer,
                running: 0,
                candidate: 0,
            },
            old_peer,
            candidate_peer,
            events,
            commands,
            old_ticket,
            ticket,
            pid,
            revision,
            replacement,
        }
    }

    fn withdraw_old(&mut self) {
        self.send_withdrawal();
        let request = NonZeroU64::new(self.ticket.request).unwrap();
        self.mbb.poll();
        assert!(
            matches!(self.commands.try_recv().unwrap(), AudioCommand::VisualWithdrawn(value) if value == request)
        );
        assert_eq!(
            receive(&mut self.candidate_peer, 4096).unwrap()["command"],
            "activate"
        );
        assert!(self.mbb.server().active["A"].visual.withdrawn);
        self.mbb.server().output_owners_invariant().unwrap();
    }

    fn send_withdrawal(&mut self) {
        let request = NonZeroU64::new(self.ticket.request).unwrap();
        self.events
            .send(AudioEvent::ProducerJoined {
                request,
                epoch: NonZeroU64::new(self.old_ticket.request).unwrap(),
            })
            .unwrap();
        self.mbb.server().poll_controller_audio().unwrap();
        let command = receive(&mut self.old_peer, 4096).unwrap();
        let withdrawal = crate::manager_visual::request(&command["withdrawal"]).unwrap();
        let receipt = crate::manager_visual::receipt_value(wlr_platform::VisualWithdrawalReceipt {
            request: withdrawal,
            binding: withdrawal.expected,
        });
        send(
            &mut self.old_peer,
            &json!({"event":"visual-withdrawn", "request":self.old_ticket.request,
                "sequence":1, "receipt":receipt}),
        )
        .unwrap();
    }

    fn fresh_frame(&mut self) {
        let request = self.ticket.request;
        send(
            &mut self.candidate_peer,
            &json!({"event":"first-present-submitted", "request":request,
                "sequence":1, "confirmation":0}),
        )
        .unwrap();
        self.mbb.poll();
        assert!(
            matches!(self.commands.try_recv().unwrap(), AudioCommand::VisualWindow { request: value, .. } if value.get() == request)
        );
        assert!(
            matches!(self.commands.try_recv().unwrap(), AudioCommand::FreshSubmit(value) if value.get() == request)
        );
        let server = self.mbb.server();
        assert_eq!(server.active["A"].ticket, self.old_ticket);
        assert_eq!(server.candidates["A"].stage, Stage::AudioHandoff);
        server.output_owners_invariant().unwrap();
        assert_independent_candidate_shows(server, self.ticket);
    }

    fn accept_replacement(&mut self) -> u64 {
        let revision = accept_assignment(self.mbb.server(), &self.replacement);
        self.assert_handoff_queued(revision);
        revision
    }

    fn assert_handoff_queued(&mut self, revision: u64) {
        let server = self.mbb.server();
        server.output_owners_invariant().unwrap();
        assert_independent_candidate_shows(server, self.ticket);
        assert_eq!(server.candidates["A"].owned.id(), self.pid);
        assert_eq!(server.candidates["A"].stop, WorkerStop::NotRequested);
        assert!(!server.candidates["A"].superseded());
        assert_eq!(server.candidates["A"].stage, Stage::AudioHandoff);
        assert!(server.owners("A").preparing.is_none());
        assert!(server.launch_owed_for("A"));
        assert!(server.group_candidates.is_empty());
        assert_eq!(server.rejections.owed("A"), Some(revision));
        assert!(transaction_outcomes(server, revision).is_empty());
        assert_superseded(server, &[("A", self.revision)]);
    }

    fn accept_cut(&mut self) {
        let request = self.ticket.request;
        let cut = CutReceipt::parse(
            &json!({"request":request, "generation":1, "output_frame":480,
                "epoch":request, "origin":0, "ordinal":1}),
            request,
        )
        .unwrap();
        self.events.send(AudioEvent::Cut(cut)).unwrap();
        self.mbb.server().poll_controller_audio().unwrap();
        let server = self.mbb.server();
        server.output_owners_invariant().unwrap();
        assert_independent_candidate_shows(server, self.ticket);
        retire_independent_worker_for_test(
            &mut self.old_peer,
            server.active.get_mut("A").unwrap(),
            None,
        );
    }

    fn confirm_handoff(&mut self) {
        self.mbb.poll();
        assert_eq!(self.mbb.server().candidates["A"].stage, Stage::Confirming);
        self.mbb.server().output_owners_invariant().unwrap();
        send(
            &mut self.candidate_peer,
            &json!({"event":"first-present-submitted", "request":self.ticket.request,
                "sequence":1, "confirmation":1}),
        )
        .unwrap();
        self.mbb.poll();
        let server = self.mbb.server();
        server.output_owners_invariant().unwrap();
        assert_eq!(server.active["A"].owned.id(), self.pid);
        assert_active_ticket(server, self.ticket);
    }

    fn join_audio(&mut self) {
        self.mbb
            .server()
            .audio
            .get_mut("A")
            .unwrap()
            .test_actor_retired();
        self.mbb.poll_until("the audio actor retired", |server| {
            !server.audio.contains_key("A")
        });
    }
}

fn accept_assignment(server: &mut Server, assignment: &Assignment) -> u64 {
    let assignment = assignment.to_wire();
    let request = Request::set_assignment(assignment).unwrap();
    match run_accepted(server, request).unwrap() {
        ServerFrame::Result {
            reply: Reply::Accepted { revision, .. },
            ..
        } => revision,
        frame => panic!("expected accepted set-assignment, got {frame:?}"),
    }
}

fn retire_independent_worker_for_test(
    peer: &mut UnixStream,
    worker: &mut Worker,
    release: Option<&mut UnixStream>,
) {
    assert_eq!(worker.stage, Stage::Retiring);
    send(
        peer,
        &json!({"event":"retired", "request":worker.ticket.request,
            "sequence":worker.sequence, "clean":true, "ok":true}),
    )
    .unwrap();
    if let Some(release) = release {
        release.write_all(b"x").unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(exit) = worker.owned.try_wait().unwrap() {
            assert!(exit.success());
            return;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not retire after stop"
        );
        std::thread::yield_now();
    }
}

fn assert_active_ticket(server: &Server, ticket: Ticket) {
    assert!(
        matches!(server.owners("A").showing, Some(Owner::Independent {
        slot: IndependentSlot::Active, ticket: owner,
    }) if owner == ticket)
    );
    assert_eq!(server.active["A"].ticket, ticket);
}

#[test]
fn a_withdrawn_audio_handoff_owns_showing_before_it_commits() {
    let mut handoff = AudioHandoffFixture::new();
    let shown = handoff.mbb.server().state.outputs["A"].confirmed.clone();
    handoff.withdraw_old();
    let server = handoff.mbb.server();
    assert_independent_candidate_shows(server, handoff.ticket);
    assert!(server.owners("A").preparing.is_none());
    assert_eq!(server.state.outputs["A"].confirmed, shown);
    assert!(transaction_outcomes(server, handoff.revision).is_empty());

    handoff.fresh_frame();
    let server = handoff.mbb.server();
    assert!(server.owners("A").preparing.is_none());
    assert!(transaction_outcomes(server, handoff.revision).is_empty());
    handoff.accept_cut();
    handoff.confirm_handoff();
    assert_eq!(
        transaction_outcomes(handoff.mbb.server(), handoff.revision),
        [("A", TransactionPhase::Committed, None)]
    );
}

#[test]
fn a_new_independent_assignment_waits_for_the_withdrawn_audio_handoff() {
    let mut handoff = AudioHandoffFixture::new();
    let incoming = handoff.mbb.server().desired["A"].clone();
    handoff.withdraw_old();
    let revision = handoff.accept_replacement();
    handoff.mbb.poll();
    handoff.assert_handoff_queued(revision);
    handoff.fresh_frame();
    handoff.assert_handoff_queued(revision);

    let (replacement, mut peer) = handoff.mbb.runtime.base.cpu_worker("A");
    let pid = replacement.owned.id();
    seam::hand_in_output_candidate(replacement);
    let old_ticket = handoff.old_ticket;
    let scopes = handoff.mbb.runtime.base.root.clone();
    handoff
        .mbb
        .server()
        .recovery
        .test_hold_removable_generation("A", old_ticket, &scopes);
    let scope_events = scopes.join(format!("worker-{}/cgroup.events", old_ticket.request));
    std::fs::write(&scope_events, "populated 1\n").unwrap();
    handoff.accept_cut();
    handoff.mbb.poll();
    handoff.assert_handoff_queued(revision);
    assert!(
        handoff
            .mbb
            .server()
            .recovery
            .has_generation(old_ticket.request)
    );
    std::fs::write(scope_events, "populated 0\n").unwrap();
    handoff.mbb.poll();
    assert!(
        !handoff
            .mbb
            .server()
            .recovery
            .has_generation(old_ticket.request)
    );
    handoff.confirm_handoff();
    assert_eq!(
        handoff.mbb.server().state.outputs["A"].confirmed.as_ref(),
        Some(&incoming)
    );
    handoff.join_audio();
    let server = handoff.mbb.server();
    server.output_owners_invariant().unwrap();
    assert_active_ticket(server, handoff.ticket);
    assert_eq!(server.candidates["A"].owned.id(), pid);
    let request = server.candidates["A"].ticket.request;
    assert_ne!(request, handoff.ticket.request);
    assert!(transaction_outcomes(server, revision).is_empty());
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
    ] {
        send(&mut peer, &event).unwrap();
        handoff.mbb.poll();
        handoff.mbb.server().output_owners_invariant().unwrap();
        assert!(transaction_outcomes(handoff.mbb.server(), revision).is_empty());
    }
    retire_independent_worker_for_test(
        &mut handoff.candidate_peer,
        handoff.mbb.server().active.get_mut("A").unwrap(),
        None,
    );
    handoff.mbb.poll();
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":request,
        "sequence":1,"confirmation":1}),
    )
    .unwrap();
    handoff.mbb.poll();

    let server = handoff.mbb.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.active["A"].owned.id(), pid);
    let active = server.active["A"].ticket;
    assert_eq!(active.request, request);
    assert_active_ticket(server, active);
    assert_eq!(
        server.state.outputs["A"].confirmed.as_ref(),
        Some(&handoff.replacement)
    );
    assert_first_frame_commit(server, revision, &["A"]);
    assert_superseded(server, &[("A", handoff.revision)]);
}

#[test]
fn a_new_shared_assignment_waits_for_the_withdrawn_audio_handoff() {
    let (mut candidate_release, candidate_gate) = UnixStream::pair().unwrap();
    let (mut sibling_release, sibling_gate) = UnixStream::pair().unwrap();
    let mut handoff = AudioHandoffFixture::with_candidate(true, |fixture, name| {
        fixture.cpu_worker_with_exit_gate(name, candidate_gate)
    });
    let incoming = handoff.mbb.server().desired["A"].clone();
    let (mut sibling, mut sibling_peer) = handoff
        .mbb
        .runtime
        .base
        .cpu_worker_with_exit_gate("B", sibling_gate);
    let server = handoff.mbb.server();
    sibling.ticket = server.state.reserve_group_root().unwrap();
    server.state.outputs.get_mut("B").unwrap().running = true;
    server.active.insert("B".into(), sibling);
    handoff.withdraw_old();
    let group_id = planned_audio_replacement_group();
    let mut peer = supply_group_root(&mut handoff.mbb, &group_id);
    let revision = handoff.accept_replacement();
    assert_eq!(
        handoff.mbb.server().desired_group_of("A").as_deref(),
        Some(group_id.as_str())
    );
    assert!(
        handoff
            .mbb
            .server()
            .launches()
            .contains(&Launch::Group(group_id.clone()))
    );
    handoff.mbb.poll();
    handoff.assert_handoff_queued(revision);
    handoff.fresh_frame();
    handoff.assert_handoff_queued(revision);
    handoff.accept_cut();
    handoff.confirm_handoff();

    let server = handoff.mbb.server();
    let root = server.group_candidates[&group_id].worker.ticket;
    assert_eq!(
        server.state.outputs["A"].confirmed.as_ref(),
        Some(&incoming)
    );
    assert!(transaction_outcomes(server, revision).is_empty());
    prepare_group_frames(&mut handoff.mbb, &group_id, root, &mut peer);
    assert_active_ticket(handoff.mbb.server(), handoff.ticket);
    assert!(transaction_outcomes(handoff.mbb.server(), revision).is_empty());
    present_group_frames(&mut handoff.mbb, &group_id, root, 0, &mut peer);
    present_group_frames(&mut handoff.mbb, &group_id, root, 1, &mut peer);
    assert!(transaction_outcomes(handoff.mbb.server(), revision).is_empty());
    retire_independent_worker_for_test(
        &mut handoff.candidate_peer,
        handoff.mbb.server().active.get_mut("A").unwrap(),
        Some(&mut candidate_release),
    );
    retire_independent_worker_for_test(
        &mut sibling_peer,
        handoff.mbb.server().active.get_mut("B").unwrap(),
        Some(&mut sibling_release),
    );
    handoff.join_audio();
    handoff.mbb.poll();
    let server = handoff.mbb.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    let group = &server.groups[&group_id];
    assert_eq!(group.worker.ticket, root);
    for member in &group.members {
        let expected = &member.expected.address;
        assert!(
            matches!(server.owners(&expected.output).showing, Some(Owner::Member {
            slot: GroupSlot::Running, address, ..
        }) if address == expected)
        );
    }
    assert_eq!(
        server.state.outputs["A"].confirmed.as_ref(),
        Some(&handoff.replacement)
    );
    assert_first_frame_commit(server, revision, &["A", "B"]);
    assert_superseded(server, &[("A", handoff.revision)]);
}

fn planned_audio_replacement_group() -> String {
    use crate::manager_runtime::topology::{PlannedProcess, TopologyPlan};
    use crate::manager_runtime::topology_apply::merge::seam::plan_with;
    use wlr_control::protocol::SeparateReason;

    plan_with(|assignments, _, _| {
        let processes: Vec<_> = match (assignments.get("A"), assignments.get("B")) {
            (Some(a), Some(b)) if a.project == b.project => vec![PlannedProcess::Shared {
                id: "desk".into(),
                outputs: vec!["A".into(), "B".into()],
            }],
            _ => assignments
                .keys()
                .map(|output| PlannedProcess::Separate {
                    output: output.clone(),
                    reason: SeparateReason::Disabled,
                })
                .collect(),
        };
        TopologyPlan::from_iter(processes)
    });
    "desk".into()
}

fn assert_first_frame_commit(server: &Server, revision: u64, outputs: &[&str]) {
    let mut events = transaction_outcomes(server, revision);
    events.sort_unstable_by_key(|event| event.0);
    let expected: Vec<_> = outputs
        .iter()
        .map(|&name| (name, TransactionPhase::Committed, None))
        .collect();
    assert_eq!(events, expected);
    for &name in outputs {
        assert!(
            server
                .events
                .iter()
                .any(|event| matches!(event, Event::Transaction {
            output, revision: event_revision, phase: TransactionPhase::Committed,
            applied: Some(Applied::FirstFrame), ..
        } if output == name && *event_revision == revision))
        );
    }
}

#[test]
fn failed_activation_delivery_after_valid_audio_withdrawal_fails_the_revision_once() {
    let mut handoff = AudioHandoffFixture::with_candidate(false, Fixture::hung_worker);
    handoff.send_withdrawal();
    handoff.candidate_peer.shutdown(Shutdown::Read).unwrap();

    let server = handoff.mbb.server();
    for _ in 0..2 {
        server.poll().unwrap();
        server.settle_transactions();
        assert!(server.active["A"].visual.withdrawn);
        assert_eq!(server.candidates["A"].ticket, handoff.ticket);
        assert_eq!(server.candidates["A"].owned.id(), handoff.pid);
        assert_ne!(server.candidates["A"].stop, WorkerStop::NotRequested);
        assert!(server.owners("A").showing.is_none());
        assert_eq!(server.rejections.owed("A"), None);
        assert_eq!(
            transaction_outcomes(server, handoff.revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::ActivationFailed)
            )]
        );
    }
}

#[test]
fn a_withdrawn_audio_handoff_fault_fails_its_own_revision_once() {
    let mut handoff = AudioHandoffFixture::with_candidate(false, Fixture::hung_worker);
    handoff.withdraw_old();
    let revision = handoff.revision;
    let server = handoff.mbb.server();
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert!(transaction_outcomes(server, revision).is_empty());

    handoff
        .events
        .send(AudioEvent::Fault("handoff audio failed".into()))
        .unwrap();
    assert!(server.poll_controller_audio().is_err());
    server.poll_controller_audio().unwrap();

    let worker = &server.candidates["A"];
    assert_eq!(worker.ticket, handoff.ticket);
    assert_eq!(worker.owned.id(), handoff.pid);
    assert_ne!(worker.stop, WorkerStop::NotRequested);
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(
        transaction_outcomes(server, revision),
        [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::ActivationFailed)
        )]
    );
}

#[test]
fn a_withdrawn_audio_handoff_timeout_fails_the_waiting_assignment_once() {
    let mut handoff = AudioHandoffFixture::with_candidate(false, Fixture::hung_worker);
    handoff.withdraw_old();
    let revision = handoff.accept_replacement();
    let ticket = handoff.ticket;
    let server = handoff.mbb.server();
    server.candidates.get_mut("A").unwrap().deadline =
        Some(Instant::now() - Duration::from_secs(1));
    // A real frame from B arriving at this point cannot reopen the handoff.
    send(
        &mut handoff.candidate_peer,
        &json!({"event":"first-present-submitted",
        "request":ticket.request, "sequence":1, "confirmation":0}),
    )
    .unwrap();
    assert_audio_handoff_failure(&mut handoff, revision, ProblemCode::ActivationFailed);
}

#[test]
fn a_withdrawn_audio_handoff_failure_blocks_a_shared_merge_that_cannot_fit() {
    let mut handoff = AudioHandoffFixture::with_candidate(true, Fixture::hung_worker);
    handoff.withdraw_old();
    let id = planned_audio_replacement_group();
    // Applying a merge can fall back to break-before-make before polling launches.
    handoff.mbb.runtime.base.low_memory();
    let revision = handoff.accept_replacement();
    assert_eq!(
        handoff.mbb.server().desired_group_of("A").as_deref(),
        Some(id.as_str())
    );
    handoff.candidate_peer.shutdown(Shutdown::Write).unwrap();
    assert_audio_handoff_failure(&mut handoff, revision, ProblemCode::ActivationFailed);
    assert!(handoff.mbb.server().group_candidates.is_empty());
}

#[test]
fn a_withdrawn_audio_handoff_cut_timeout_fails_the_waiting_assignment_once() {
    let mut handoff = AudioHandoffFixture::with_candidate(false, Fixture::hung_worker);
    handoff.withdraw_old();
    let revision = handoff.accept_replacement();
    handoff.fresh_frame();
    handoff
        .mbb
        .server()
        .audio
        .get_mut("A")
        .unwrap()
        .test_set_cut_deadline(Instant::now() - Duration::from_secs(1));
    assert_audio_handoff_failure(&mut handoff, revision, ProblemCode::AudioFailed);
}

#[test]
fn a_withdrawn_audio_handoff_reports_recovery_before_candidate_cleanup() {
    for event in [
        json!({"event":"cleanup-unconfirmed", "error":"candidate cleanup failed"}),
        json!({"event":"retired", "clean":true, "ok":false, "cause":"compositor-lost"}),
    ] {
        let mut handoff = AudioHandoffFixture::with_candidate(false, Fixture::hung_worker);
        handoff.withdraw_old();
        let revision = handoff.accept_replacement();
        let mut event = event;
        event["request"] = json!(handoff.ticket.request);
        event["sequence"] = json!(1);
        send(&mut handoff.candidate_peer, &event).unwrap();
        assert_audio_handoff_failure(&mut handoff, revision, ProblemCode::ActivationFailed);
    }
}

fn assert_audio_handoff_failure(
    handoff: &mut AudioHandoffFixture,
    revision: u64,
    recovery_code: ProblemCode,
) {
    for _ in 0..2 {
        handoff.mbb.poll();
        let server = handoff.mbb.server();
        server.settle_transactions();
        server.output_owners_invariant().unwrap();
        let worker = &server.candidates["A"];
        assert_eq!(worker.ticket, handoff.ticket);
        assert_eq!(worker.owned.id(), handoff.pid);
        assert_ne!(worker.stop, WorkerStop::NotRequested);
        assert!(server.owners("A").showing.is_none());
        assert!(server.owners("A").preparing.is_none());
        assert_eq!(server.desired["A"], handoff.replacement);
        assert_eq!(server.rejections.owed("A"), None);
        let recovery = server.recovery_requirement("A").unwrap();
        assert_eq!(recovery.code, recovery_code);
        assert!(recovery.message.is_some());
        assert_eq!(
            transaction_outcomes(server, handoff.revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::Superseded)
            )]
        );
        let outputs = if server.desired_group_of("A").is_some() {
            &["A", "B"][..]
        } else {
            &["A"][..]
        };
        let expected: Vec<_> = outputs
            .iter()
            .map(|&output| {
                (
                    output,
                    TransactionPhase::Failed,
                    Some(RejectedCode::RecoveryRequired),
                )
            })
            .collect();
        let mut outcomes = transaction_outcomes(server, revision);
        outcomes.sort_unstable_by_key(|event| event.0);
        assert_eq!(outcomes, expected);
    }
}

#[test]
fn initial_hosted_audio_activates_once_per_configure_sequence() {
    use crate::managed_audio::{Event as AudioEvent, Output};
    use crate::manager_runtime::controller_audio::Slot;
    use std::io::{BufRead as _, BufReader, ErrorKind};
    use std::num::NonZeroU64;

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut candidate, mut peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    let (output, events, _commands) = Output::cpu_channel();
    let project = assignment.project.clone();
    let ticket = server.state.begin(assignment, Instant::now()).unwrap();
    let request = ticket.request;
    candidate.ticket = ticket;
    candidate.sequence = 0;
    candidate.stage = Stage::Waiting;
    candidate.audio_hosted = true;
    server.candidates.insert("A".into(), candidate);
    server
        .audio
        .insert("A".into(), Slot::test_initial(output, &project, request));
    events
        .send(AudioEvent::InitialReady(NonZeroU64::new(request).unwrap()))
        .unwrap();
    server.poll_controller_audio().unwrap();
    let audio = server.audio["A"].status();
    assert_eq!(audio["phase"], "Initial");
    assert_eq!(audio["ready"], true);
    peer.set_nonblocking(true).unwrap();

    for sequence in 1_u64..=2 {
        send(
            &mut peer,
            &json!({"event":"configuring","request":request,"sequence":sequence}),
        )
        .unwrap();
        server.poll().unwrap();
        assert_eq!(server.candidates["A"].stage, Stage::Preparing);
        send(
            &mut peer,
            &json!({"event":"prepared","request":request,"sequence":sequence,
                "width":1,"height":1,"rgba_bytes":4}),
        )
        .unwrap();
        server.poll().unwrap();
        for _ in 0..8 {
            server.poll().unwrap();
        }
        assert_eq!(server.candidates["A"].stage, Stage::Prepared);

        let mut activations = Vec::new();
        for line in BufReader::new(&mut peer).lines() {
            let line = match line {
                Ok(line) => line,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("reading worker commands for sequence {sequence}: {error}"),
            };
            let command: Value = serde_json::from_str(&line).unwrap();
            if command["command"] == "activate" {
                activations.push(command["sequence"].as_u64().unwrap());
            }
        }
        assert_eq!(activations, [sequence], "activate for sequence {sequence}");
    }
}

// не запускался
#[test]
fn an_audio_handoff_timeout_before_the_first_frame_requires_recovery() {
    let mut fixture = Fixture::new();
    let shown = fixture.assignment("A");
    let mut next = fixture.assignment("B");
    next.output = "A".into();
    fixture.install(vec![shown]);
    let (mut old, _old_peer) = fixture.cpu_worker("A");
    let (mut candidate, _candidate_peer) = fixture.hung_worker("A");
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    let touched = ["A".to_owned()].into();
    server.desired.insert("A".into(), next.clone());
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &enabled, &touched);
    server.owe_transactions(&touched);
    old.ticket = server.state.reserve_group_root().unwrap();
    candidate.ticket = prepare_independent_ticket(server, next.clone());
    candidate.stage = Stage::AudioHandoff;
    candidate.audio_hosted = true;
    candidate.deadline = Some(Instant::now());
    server.active.insert("A".into(), old);
    server.candidates.insert("A".into(), candidate);
    server.output_owners_invariant().unwrap();
    assert!(matches!(
        server.owners("A").showing,
        Some(Owner::Independent {
            slot: IndependentSlot::Active,
            ..
        })
    ));

    server.poll().unwrap();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.candidates["A"].stage, Stage::Failed);
    assert_eq!(server.desired["A"], next);
    assert!(server.output_requires_recovery("A"));
    assert_eq!(transactions(server, TransactionPhase::Failed), ["A"]);
}

// не запускался
#[test]
fn a_showing_independent_candidate_finishes_its_handoff_before_the_next_launch() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let (ticket, mut peer) = prepare_separate_a(&mut fixture);
    let first_assignment = fixture.server().desired["A"].clone();
    submit_separate_first_frame(&mut fixture, ticket, &mut peer);
    let superseded = fixture.server().rejections.owed("A").unwrap();

    let (next_worker, mut next_peer) = fixture.runtime.base.cpu_worker("A");
    seam::hand_in_output_candidate(next_worker);
    let revision = set_assignment_a(fixture.server(), shown.clone());
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_independent_candidate_shows(server, ticket);
    assert!(server.shown_outside("desk", "A"));
    assert!(server.owners("A").preparing.is_none());
    assert!(server.launch_owed_for("A"));
    assert_eq!(server.candidates["A"].stage, Stage::RetiringOld);

    acknowledge_a_detach(&mut fixture);
    fixture.poll();
    assert_eq!(fixture.server().candidates["A"].stage, Stage::Confirming);
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":1}),
    )
    .unwrap();
    fixture.poll();

    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.active["A"].ticket, ticket);
    assert_eq!(
        server.state.outputs["A"].confirmed.as_ref(),
        Some(&first_assignment)
    );
    assert_eq!(server.desired.get("A"), Some(&shown));
    let next = server.candidates["A"].ticket;
    assert_ne!(next.request, ticket.request);
    assert_eq!(server.candidate_assignment("A", next), Some(&shown));
    assert!(committed_a(server).is_empty());

    for event in [
        json!({"event":"configuring","request":next.request,"sequence":1}),
        json!({"event":"prepared","request":next.request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
    ] {
        send(&mut next_peer, &event).unwrap();
    }
    fixture.poll();
    assert_eq!(fixture.server().candidates["A"].stage, Stage::Prepared);
    assert_eq!(fixture.server().rejections.owed("A"), Some(revision));
    assert_superseded(fixture.server(), &[("A", superseded)]);
}

// не запускался
#[test]
fn a_showing_independent_candidate_failure_requires_recovery_for_newer_intent() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let member_ticket = running_member_ticket(fixture.server());
    let (ticket, mut peer) = prepare_separate_a(&mut fixture);
    submit_separate_first_frame(&mut fixture, ticket, &mut peer);

    let revision = set_assignment_a(fixture.server(), shown.clone());
    peer.shutdown(Shutdown::Write).unwrap();
    fixture.poll();

    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.desired.get("A"), Some(&shown));
    let output = &server.state.outputs["A"];
    assert_eq!(
        server.launch_stop("A").map(|problem| &problem.code),
        Some(&wlr_control::protocol::ProblemCode::ActivationFailed)
    );
    assert!(output.candidate.is_none());
    assert_member_ticket(server, member_ticket);
    assert!(
        server
            .events
            .iter()
            .any(|event| matches!(event, Event::Transaction {
        output, phase: TransactionPhase::Failed, revision: failed, ..
    } if output == "A" && *failed == revision))
    );
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
}

fn submit_separate_first_frame(fixture: &mut MbbFixture, ticket: Ticket, peer: &mut UnixStream) {
    send(
        peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":0}),
    )
    .unwrap();
    fixture.poll();
    assert_eq!(fixture.server().candidates["A"].stage, Stage::RetiringOld);
}

#[test]
fn a_member_detach_timeout_keeps_the_showing_separate_replacement() {
    let mut fixture = MbbFixture::new();
    let (ticket, mut peer) = prepare_separate_a(&mut fixture);
    submit_separate_first_frame(&mut fixture, ticket, &mut peer);
    let server = fixture.server();
    let wanted = server.desired["A"].clone();
    let revision = server.rejections.owed("A").unwrap();
    let pid = server.candidates["A"].owned.id();
    server.groups.get_mut("desk").unwrap().members[0].deadline =
        Some(Instant::now() - Duration::from_secs(1));

    for _ in 0..3 {
        fixture.poll();
        let server = fixture.server();
        server.settle_transactions();
        server.output_owners_invariant().unwrap();
        assert_independent_candidate_shows(server, ticket);
        let candidate = &server.candidates["A"];
        assert_eq!(candidate.stage, Stage::RetiringOld);
        assert_eq!(candidate.owned.id(), pid);
        assert_eq!(candidate.stop, WorkerStop::NotRequested);
        assert!(server.output_held_by_group("A"));
        let status = server.wire_status(&mut WireCache::default());
        assert_eq!(
            output_of(&status, "A").recovery.as_ref().unwrap().code,
            ProblemCode::CleanupUnconfirmed
        );
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
    }

    acknowledge_a_detach(&mut fixture);
    fixture.poll();
    let server = fixture.server();
    assert!(!server.output_held_by_group("A"));
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(server.candidates["A"].stage, Stage::Confirming);

    let reply = run_accepted(
        server,
        Request::Recover {
            outputs: outputs(Some("A")),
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
    let retry = server.revision;
    assert!(retry > revision);
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":1}),
    )
    .unwrap();
    fixture.poll();
    let server = fixture.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.active["A"].ticket, ticket);
    assert_eq!(server.active["A"].owned.id(), pid);
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&wanted));
    assert_first_frame_commit(server, retry, &["A"]);
    assert_eq!(
        transaction_outcomes(server, revision),
        [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::RecoveryRequired)
        )]
    );
}

#[test]
fn a_member_detach_timeout_fails_the_next_change_behind_a_showing_replacement() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture.runtime.base.hung_worker("A");
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    submit_separate_first_frame(&mut fixture, ticket, &mut peer);
    let server = fixture.server();
    let replacement = server.desired["A"].clone();
    let superseded = server.rejections.owed("A").unwrap();
    let revision = set_assignment_a(fixture.server(), shown.clone());
    let server = fixture.server();
    let root = server.groups.get_mut("desk").unwrap();
    let (pid, root_ticket) = (root.worker.owned.id(), root.worker.ticket);
    let sibling = root.members[1].expected.address.clone();
    assert_eq!(root.members[0].stage, MemberStage::Detaching);
    root.members[0].deadline = Some(Instant::now() - Duration::from_secs(1));
    let candidate_pid = server.candidates["A"].owned.id();
    assert!(server.launches().contains(&Launch::Output("A".into())));
    assert_eq!(server.rejections.owed("A"), Some(revision));

    for _ in 0..3 {
        fixture.poll();
        let server = fixture.server();
        server.output_owners_invariant().unwrap();
        assert_eq!(server.desired["A"], shown);
        assert_eq!(server.rejections.owed("A"), None);
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
        assert!(transaction_outcomes(server, superseded).contains(&(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::Superseded)
        )));
        assert!(server.launches().contains(&Launch::Output("A".into())));
        assert_eq!(
            server
                .recovery_requirement("A")
                .map(|problem| &problem.code),
            Some(&ProblemCode::CleanupUnconfirmed)
        );
        assert!(server.output_held_by_group("A"));
        assert!(server.live_member("A").is_none());
        assert_independent_candidate_shows(server, ticket);
        assert_eq!(server.candidates["A"].ticket, ticket);
        assert_eq!(server.candidates["A"].owned.id(), candidate_pid);
        assert_eq!(server.candidates["A"].stage, Stage::RetiringOld);
        assert_eq!(server.groups["desk"].worker.ticket, root_ticket);
        assert_eq!(server.groups["desk"].worker.owned.id(), pid);
        assert!(matches!(server.owners("B").showing,
            Some(Owner::Member { id: "desk", address, .. }) if address == &sibling
        ));
        assert!(server.recovery_requirement("B").is_none());
    }

    let server = fixture.server();
    // An accepted command answers for the member before reconciling: the
    // change waits for its receipt, which nothing else can stand in for.
    server.recover_output("A").unwrap();
    let retry = set_assignment_a(server, replacement);
    let server = fixture.server();
    assert!(server.output_held_by_group("A"));
    assert!(!server.output_requires_recovery("A"));
    assert!(transaction_outcomes(server, retry).is_empty());

    acknowledge_a_detach(&mut fixture);
    fixture.poll();
    let server = fixture.server();
    assert!(!server.output_held_by_group("A"));
    assert_eq!(
        running_member(server, "A"),
        (MemberStage::CancelledUnbound, true)
    );
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
    assert_eq!(server.groups["desk"].worker.ticket, root_ticket);
    assert_eq!(
        transaction_outcomes(server, revision),
        [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::RecoveryRequired)
        )]
    );
}

/// A member's detach deadline passes while its separate replacement has not
/// shown a frame yet. The replacement is stopped, its change ends once with
/// `recovery-required` and the member keeps its output until its receipt.
#[test]
fn a_member_detach_timeout_stops_a_replacement_that_does_not_show_yet() {
    let mut fixture = MbbFixture::new();
    let (ticket, _peer) = prepare_separate_a(&mut fixture);
    let server = fixture.server();
    let revision = server.rejections.owed("A").unwrap();
    assert_eq!(server.candidates["A"].stage, Stage::Prepared);
    let root = server.groups.get_mut("desk").unwrap();
    let root_ticket = root.worker.ticket;
    let sibling = root.members[1].expected.address.clone();
    // The detach of A went out before the replacement's first frame and the
    // root never confirms it.
    let member = &mut root.members[0];
    assert_eq!(member.expected.address.output, "A");
    member.stop_requested = true;
    member.stage = MemberStage::Detaching;
    member.deadline = Some(Instant::now() - Duration::from_secs(1));

    fixture.poll_until("the blocked replacement's change ended", |server| {
        !transaction_outcomes(server, revision).is_empty()
    });
    for _ in 0..3 {
        fixture.poll();
        let server = fixture.server();
        server.settle_transactions();
        server.output_owners_invariant().unwrap();
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
        assert_eq!(server.rejections.owed("A"), None);
        assert!(!matches!(
            server.owners("A").showing,
            Some(Owner::Independent { .. })
        ));
        if let Some(candidate) = server.candidates.get("A") {
            assert_eq!(candidate.ticket, ticket);
            assert_ne!(candidate.stop, WorkerStop::NotRequested);
        }
        assert!(server.output_held_by_group("A"));
        assert_eq!(running_member(server, "A"), (MemberStage::Detaching, true));
        assert!(server.groups["desk"].members[0].detach_overdue());
        assert_eq!(
            server
                .recovery_requirement("A")
                .map(|problem| &problem.code),
            Some(&ProblemCode::CleanupUnconfirmed)
        );
        assert_eq!(server.groups["desk"].worker.ticket, root_ticket);
        assert!(matches!(server.owners("B").showing,
            Some(Owner::Member { id: "desk", address, .. }) if address == &sibling
        ));
        assert!(server.recovery_requirement("B").is_none());
    }
}

/// The member of A kept its output past the detach deadline, and the change
/// that waited for it failed. The user picks another wallpaper for A: that one
/// waits for the member instead of failing at once, B keeps its picture, and
/// the detach lets the launch through. A wait that runs out fails it once.
#[test]
fn a_new_wallpaper_waits_for_a_member_past_its_detach_deadline() {
    for acknowledged in [true, false] {
        let mut fixture = MbbFixture::new();
        let (ticket, _peer) = prepare_separate_a(&mut fixture);
        let scopes = fixture.runtime.base.root.join("replaced-scopes");
        fs::create_dir(&scopes).unwrap();
        let server = fixture.server();
        server
            .recovery
            .test_hold_removable_generation("A", ticket, &scopes);
        let first = server.rejections.owed("A").unwrap();
        let member = &mut server.groups.get_mut("desk").unwrap().members[0];
        assert_eq!(member.expected.address.output, "A");
        member.stop_requested = true;
        member.stage = MemberStage::Detaching;
        member.deadline = Some(Instant::now() - Duration::from_secs(1));
        fixture.poll_until("the first change failed", |server| {
            !transaction_outcomes(server, first).is_empty()
        });
        assert!(fixture.server().output_requires_recovery("A"));

        let another = Assignment {
            output: "A".into(),
            ..fixture.runtime.base.scene_assignment("another")
        };
        let server = fixture.server();
        run_accepted(server, apply_request(&[another], None, None)).unwrap();
        let revision = server.rejections.owed("A").expect("the new change waits");
        assert!(!server.output_requires_recovery("A"));
        // The replaced process ends without a receipt and its scope proves it:
        // that end belongs to the first change, not to the new one.
        fixture.poll_until("the replaced process is gone", |server| {
            !server.recovery.has_generation(ticket.request)
        });
        for _ in 0..3 {
            fixture.poll();
            fixture.server().settle_transactions();
        }
        let server = fixture.server();
        assert!(
            transaction_outcomes(server, revision).is_empty(),
            "{:?}",
            server.events.iter().collect::<Vec<_>>()
        );
        assert!(server.launch_owed_for("A"));
        assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
        assert!(server.recovery_requirement("B").is_none());

        if acknowledged {
            acknowledge_a_detach(&mut fixture);
            fixture.poll_until("A is free for its launch", |server| {
                !server.output_held_by_group("A")
            });
            let server = fixture.server();
            assert!(!server.output_requires_recovery("A"));
            assert!(transaction_outcomes(server, revision).is_empty());
        } else {
            let server = fixture.server();
            let later = Instant::now() + Duration::from_secs(60);
            server.poll_owned_recovery_at(later).unwrap();
            assert_eq!(
                transaction_outcomes(server, revision),
                [(
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::RecoveryRequired)
                )]
            );
            assert!(server.output_requires_recovery("A"));
            assert!(server.recovery_requirement("B").is_none());
        }
    }
}

fn assert_independent_candidate_shows(server: &Server, ticket: Ticket) {
    assert!(
        matches!(server.owners("A").showing, Some(Owner::Independent {
        slot: IndependentSlot::Candidate, ticket: owner,
    }) if owner == ticket)
    );
}

// не запускался
#[test]
fn the_group_candidate_owns_showing_after_its_first_frames() {
    let mut fixture = MbbFixture::new();
    let previous = fixture.server().desired_edit();
    fixture.arm();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert!(matches!(
        server.owners("A").showing,
        Some(Owner::Member {
            slot: GroupSlot::Running,
            ..
        })
    ));
    assert!(matches!(
        server.owners("A").preparing,
        Some(Owner::Member {
            slot: GroupSlot::Candidate,
            ..
        })
    ));

    fixture.present_all();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    for member in &server.group_candidates["desk"].members {
        let address = &member.expected.address;
        assert!(
            matches!(server.owners(&address.output).showing, Some(Owner::Member {
            id: "desk", slot: GroupSlot::Candidate, address: owner, ..
        }) if owner == address)
        );
        assert!(server.owners(&address.output).preparing.is_none());
    }

    // A newer plan can arrive while the previous generation is withdrawing.
    server.set_desired(&previous).unwrap();
    assert!(!server.supersede_group_candidate("desk").unwrap());
    server.output_owners_invariant().unwrap();
    assert!(matches!(
        server.owners("A").showing,
        Some(Owner::Member {
            slot: GroupSlot::Candidate,
            ..
        })
    ));
    assert!(server.owners("A").preparing.is_none());
    assert!(server.launch_owed_for("A"));
}

fn reconfigure_running_a(fixture: &mut MbbFixture) -> (MemberAddress, wlr_platform::VisualBinding) {
    let address = fixture.server().groups["desk"]
        .members
        .iter()
        .find(|member| member.expected.address.output == "A")
        .unwrap()
        .expected
        .address
        .clone();
    let binding = crate::manager_visual::binding(&json!({"connection":1,"surface":1,"geometry":2,
            "physical":[16,8],"logical":[16,8],"scale120":120}))
    .unwrap();
    send_member(
        &mut fixture.running_peer,
        fixture.running,
        &address,
        MemberEvent::VisualState {
            binding,
            sequence: 2,
        },
    );
    fixture.poll();
    fixture.server().output_owners_invariant().unwrap();
    (address, binding)
}

// не запускался
#[test]
fn a_live_property_change_keeps_a_reconfiguring_member_on_its_ticket() {
    use crate::manager_runtime::group_runtime::transitions::{Fit, fit};

    super::topology_command::desk_planner();
    let mut fixture = super::topology_detach::running();
    let server = &mut fixture.base.server;
    for name in ["A", "B"] {
        super::topology_detach::bind(server, name);
    }
    server.output_owners_invariant().unwrap();
    let group = &server.groups["desk"];
    let root = group.worker.ticket;
    let address = group.members[0].expected.address.clone();
    assert_eq!(address.output, "A");
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));

    let project = &server.desired["A"].project;
    std::fs::write(
        project.join("project.json"),
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"tint":{"type":"color","value":"1 1 1","text":"Tint","order":1}}}}"#,
    )
    .unwrap();
    std::fs::write(
        project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[{"image":"models/a.json","color":{"user":"tint","value":"1 1 1"}}]}"#,
    )
    .unwrap();
    change_members(server, |assignment| {
        assignment["properties"] = json!({"tint":{"type":"color","value":[1.0,0.0,0.0]}});
    })
    .unwrap();
    server.output_owners_invariant().unwrap();
    let launched = &server.groups["desk"].members[0].expected.assignment;
    assert_ne!(launched, &server.desired["A"]);
    assert_eq!(fit(launched, launched, &server.desired["A"]), Fit::Live);
    assert_eq!(server.groups["desk"].worker.ticket, root);
    assert!(server.group_candidates.is_empty() && server.launches().is_empty());
    assert!(
        received_commands(&mut fixture.peer)
            .iter()
            .any(|command| command == "set-property")
    );

    let binding = crate::manager_visual::binding(&json!({"connection":1,"surface":1,"geometry":2,
        "physical":[16,8],"logical":[16,8],"scale120":120}))
    .unwrap();
    send_member(
        &mut fixture.peer,
        root.request,
        &address,
        MemberEvent::VisualState {
            binding,
            sequence: 2,
        },
    );
    server.poll_groups().unwrap();
    server.output_owners_invariant().unwrap();
    assert_eq!(running_member(server, "A"), (MemberStage::Preparing, false));

    send_member(
        &mut fixture.peer,
        root.request,
        &address,
        MemberEvent::Prepared {
            binding,
            sequence: 2,
            receipt: RenderReceipt {
                ticket: address.ticket,
                width: 16,
                height: 8,
                rgba_bytes: 16 * 8 * 4,
            },
        },
    );
    server.poll_groups().unwrap();
    server.output_owners_invariant().unwrap();
    assert_eq!(running_member(server, "A"), (MemberStage::Submitted, false));

    for (confirmation, stage) in [(0, MemberStage::Confirming), (1, MemberStage::Active)] {
        send_member(
            &mut fixture.peer,
            root.request,
            &address,
            MemberEvent::FirstPresent(SentFrame {
                context: FrameContext {
                    binding,
                    sequence: 2,
                    confirmation,
                },
                lane: LaneSample {
                    lifetime: 1,
                    generation: 1,
                    demand: 0,
                    publication: [1, confirmation + 1],
                },
            }),
        );
        server.poll_groups().unwrap();
        server.output_owners_invariant().unwrap();
        assert_eq!(running_member(server, "A"), (stage, false));
    }

    assert_eq!(running_member_ticket(server), address.ticket);
    assert_eq!(server.groups["desk"].worker.ticket, root);
    assert!(server.state.outputs["A"].running);
    assert!(server.group_member_shows("A", &server.desired["A"]));
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
}

// не запускался
#[test]
fn a_member_failure_without_output_authority_keeps_the_shared_sibling_showing() {
    let mut fixture = MbbFixture::new();
    let (ticket, mut peer) = prepare_separate_a(&mut fixture);
    let server = fixture.server();
    let root = &server.groups["desk"];
    let (pid, root_ticket) = (root.worker.owned.id(), root.worker.ticket);
    let sibling = root.members[1].expected.address.clone();
    let worker_pid = server.candidates["A"].owned.id();
    let revision = server.rejections.owed("A").unwrap();
    let (address, _) = reconfigure_running_a(&mut fixture);
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Detaching, true)
    );
    assert!(matches!(
        fixture.server().owners("A").preparing,
        Some(Owner::Independent { slot: IndependentSlot::Candidate, ticket: owner }) if owner == ticket
    ));

    send_member(
        &mut fixture.running_peer,
        fixture.running,
        &address,
        MemberEvent::MemberFailed(
            "old geometry failed while the separate candidate prepared".into(),
        ),
    );
    fixture.poll();

    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.groups["desk"].worker.owned.id(), pid);
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
    assert!(matches!(
        server.owners("B").showing,
        Some(Owner::Member { id: "desk", .. })
    ));
    assert_eq!(server.candidates["A"].ticket, ticket);
    assert_eq!(server.candidates["A"].stage, Stage::Prepared);
    assert!(server.state.outputs["A"].last_failure.is_none());
    assert!(server.state.outputs["B"].last_failure.is_none());
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
    assert!(!server.output_held_by_group("A"));
    assert!(server.live_member("A").is_none());
    assert!(transaction_outcomes(server, revision).is_empty());

    for confirmation in [0, 1] {
        send(
            &mut peer,
            &json!({"event":"first-present-submitted","request":ticket.request,
                "sequence":1,"confirmation":confirmation}),
        )
        .unwrap();
        fixture.poll();
        if confirmation == 0 {
            assert_eq!(fixture.server().candidates["A"].stage, Stage::Confirming);
        }
    }
    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert!(!server.candidates.contains_key("A"));
    assert_eq!(server.active["A"].ticket, ticket);
    assert_eq!(server.active["A"].owned.id(), worker_pid);
    assert!(matches!(server.owners("A").showing,
        Some(Owner::Independent { slot: IndependentSlot::Active, ticket: owner }) if owner == ticket
    ));
    assert_eq!(
        server.state.outputs["A"].confirmed.as_ref(),
        server.desired.get("A")
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(
        transaction_outcomes(server, revision),
        [("A", TransactionPhase::Committed, None)]
    );
    assert!(server.events.iter().any(|event| matches!(event,
        Event::Transaction { output, revision: committed, applied: Some(Applied::FirstFrame), .. }
        if output == "A" && *committed == revision
    )));
    assert_eq!(server.groups["desk"].worker.ticket, root_ticket);
    assert_eq!(server.groups["desk"].worker.owned.id(), pid);
    assert!(matches!(server.owners("B").showing,
        Some(Owner::Member { id: "desk", address, .. }) if address == &sibling
    ));
}

// не запускался
#[test]
fn a_stale_first_frame_does_not_detach_a_member_preparing_new_geometry() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let member_ticket = running_member_ticket(fixture.server());
    let root_ticket = fixture.server().groups["desk"].worker.ticket;
    let pid = fixture.server().groups["desk"].worker.owned.id();
    fixture.server().output_owners_invariant().unwrap();
    let (mut exit_gate, child_gate) = UnixStream::pair().unwrap();
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture
            .runtime
            .base
            .cpu_worker_with_exit_gate("A", child_gate);
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    fixture.server().output_owners_invariant().unwrap();

    let superseded = fixture.server().rejections.owed("A").unwrap();
    let revision = set_assignment_a(fixture.server(), shown.clone());
    fixture.server().output_owners_invariant().unwrap();
    let (address, binding) = reconfigure_running_a(&mut fixture);
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Preparing, false),
        "the running member is preparing its new geometry"
    );

    submit_stale_first_frame(&mut fixture, ticket, &mut peer);
    fixture.server().output_owners_invariant().unwrap();
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Preparing, false),
        "the stale frame leaves the reconfiguring member in place"
    );
    finish_stale_retirement_with(&mut fixture, ticket, &mut peer, || {
        exit_gate.write_all(&[1]).unwrap();
    });
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(
        seam::separate_starts().len(),
        2,
        "no new separate start for A"
    );
    assert_member_ticket(server, member_ticket);
    assert_eq!(running_member(server, "A"), (MemberStage::Preparing, false));
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&shown));
    assert!(!transactions(server, TransactionPhase::Committed).contains(&"A".to_owned()));
    assert_superseded(server, &[("A", superseded)]);
    assert!(matches!(server.owners("A").preparing, Some(Owner::Member {
        id: "desk", slot: GroupSlot::Running, address: owner, ..
    }) if owner == &address));

    send_member(
        &mut fixture.running_peer,
        fixture.running,
        &address,
        MemberEvent::Prepared {
            binding,
            sequence: 2,
            receipt: RenderReceipt {
                ticket: member_ticket,
                width: 16,
                height: 8,
                rgba_bytes: 16 * 8 * 4,
            },
        },
    );
    fixture.poll();
    fixture.server().output_owners_invariant().unwrap();
    assert_eq!(
        running_member(fixture.server(), "A").0,
        MemberStage::Submitted
    );
    for confirmation in [0, 1] {
        send_member(
            &mut fixture.running_peer,
            fixture.running,
            &address,
            MemberEvent::FirstPresent(SentFrame {
                context: FrameContext {
                    binding,
                    sequence: 2,
                    confirmation,
                },
                lane: LaneSample {
                    lifetime: 1,
                    generation: 1,
                    demand: 0,
                    publication: [1, confirmation + 1],
                },
            }),
        );
        fixture.poll();
        fixture.server().output_owners_invariant().unwrap();
    }
    let server = fixture.server();
    server.settle_transactions();
    server.output_owners_invariant().unwrap();
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    assert_member_ticket(server, member_ticket);
    assert_eq!(server.groups["desk"].worker.ticket, root_ticket);
    assert_eq!(server.groups["desk"].worker.owned.id(), pid);
    assert_eq!(seam::separate_starts().len(), 2);
    assert_eq!(committed_a(server), [revision]);
    assert_superseded(server, &[("A", superseded)]);
}

// не запускался
#[test]
fn stopping_a_separating_member_discards_its_late_prepared_without_failing_its_sibling() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    fixture.bind_and_prepare(1);
    fixture.advance().unwrap();
    fixture.present(1, 0).unwrap();
    fixture.present(1, 1).unwrap();
    fixture.advance().unwrap();
    let group = fixture.group.take().unwrap();
    let address = group.members[0].expected.address.clone();
    let sibling = group.members[1].expected.address.clone();
    let root_ticket = group.worker.ticket;
    let pid = group.worker.owned.id();
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    server.separating.insert("desk".into());
    server.output_owners_invariant().unwrap();
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));

    let binding = binding(1);
    send_member(
        &mut fixture.peer,
        root_ticket.request,
        &address,
        MemberEvent::VisualState {
            binding,
            sequence: 1,
        },
    );
    server.poll_groups().unwrap();
    server.output_owners_invariant().unwrap();
    assert_eq!(running_member(server, "A"), (MemberStage::Preparing, false));
    assert_eq!(
        server.state.outputs["A"].pending.as_ref().unwrap().ticket,
        address.ticket
    );

    let request = Request::Stop {
        outputs: Some(OutputSet::new(vec!["A".into()]).unwrap()),
    };
    let reply = run_accepted(server, request).unwrap();
    assert!(matches!(
        reply,
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    server.output_owners_invariant().unwrap();
    assert_eq!(running_member(server, "A"), (MemberStage::Detaching, true));
    assert!(server.state.outputs["A"].pending.is_none());

    send_member(
        &mut fixture.peer,
        root_ticket.request,
        &address,
        MemberEvent::Prepared {
            binding,
            sequence: 1,
            receipt: RenderReceipt {
                ticket: address.ticket,
                width: 8,
                height: 4,
                rgba_bytes: 8 * 4 * 4,
            },
        },
    );
    server.poll_groups().unwrap();
    server.output_owners_invariant().unwrap();
    let group = &server.groups["desk"];
    assert!(!group.stopping && !group.crashed && group.error.is_none());
    assert_eq!(group.worker.ticket, root_ticket);
    assert_eq!(group.worker.owned.id(), pid);
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
    assert!(matches!(server.owners("B").showing, Some(Owner::Member {
        id: "desk", slot: GroupSlot::Running, address: owner, ..
    }) if owner == &sibling));
    assert!(server.state.outputs["B"].last_failure.is_none());
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
}

// не запускался
#[test]
fn a_detaching_member_failure_releases_only_its_own_ticket() {
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(1);
    fixture.advance().unwrap();
    fixture.present(1, 0).unwrap();
    fixture.present(1, 1).unwrap();
    fixture.advance().unwrap();
    fixture.bind_and_prepare(0);

    let group = fixture.group.take().unwrap();
    let address = group.members[0].expected.address.clone();
    let root = group.worker.ticket.request;
    let server = &mut fixture.base.server;
    server.enabled = ["A", "B"].map(String::from).into();
    server.groups.insert("desk".into(), group);
    // A leaves Shared while its member still holds a preparing ticket.
    server.apply_detach("desk", "A").unwrap();
    assert_eq!(running_member(server, "A"), (MemberStage::Detaching, true));
    assert_member_ticket(server, address.ticket);

    let next = server.desired["A"].clone();
    let ticket = server.state.begin_candidate(next, Instant::now()).unwrap();
    server
        .state
        .group_member_bound("A", ticket, Instant::now())
        .unwrap();
    send_member(
        &mut fixture.peer,
        root,
        &address,
        MemberEvent::MemberFailed("member failed during detach".into()),
    );
    server.poll_groups().unwrap();

    server.output_owners_invariant().unwrap();
    let output = &server.state.outputs["A"];
    assert!(output.pending.is_none());
    assert_eq!(
        output.candidate.as_ref().map(|slot| slot.ticket),
        Some(ticket)
    );
    assert_eq!(output.connection, crate::manager::Connection::Present);
    assert!(output.last_failure.is_none() && server.launch_stop("A").is_none());
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
    assert_eq!(server.groups["desk"].worker.ticket.request, root);
    assert!(transactions(server, TransactionPhase::Failed).is_empty());
}

fn send_member(peer: &mut UnixStream, root: u64, address: &MemberAddress, event: MemberEvent) {
    let message = Message::Member {
        address: address.clone(),
        event,
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        peer,
        &json!({"event":"shared-member","request":root,"message":message}),
    )
    .unwrap();
}

// не запускался
#[test]
fn a_stale_first_frame_retires_before_a_third_assignment_starts() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let member_ticket = running_member_ticket(fixture.server());
    let (ticket, mut peer) = prepare_separate_a(&mut fixture);
    let mut third = fixture.runtime.base.assignment("D");
    third.output = "A".into();
    assert_ne!(&third, &shown);
    assert_ne!(&third, &fixture.server().desired["A"]);

    let superseded = fixture.server().rejections.owed("A").unwrap();
    // A deadline that expired during preparation is stale by the time C
    // is accepted. Retirement gets a separate cleanup deadline.
    let expired_preparation = Instant::now();
    let worker = fixture.server().candidates.get_mut("A").unwrap();
    assert_eq!(worker.stage, Stage::Prepared);
    worker.deadline = Some(expired_preparation);
    set_assignment_a(fixture.server(), third.clone());
    assert!(fixture.server().candidates["A"].deadline.unwrap() > expired_preparation);
    submit_stale_first_frame(&mut fixture, ticket, &mut peer);
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Active, false)
    );
    assert_eq!(
        seam::separate_starts().len(),
        2,
        "the third assignment waits for retirement"
    );

    finish_stale_retirement(&mut fixture, ticket, &mut peer);
    fixture.poll_until("the third assignment started", |_| {
        seam::separate_starts().len() == 3
    });
    let starts = seam::separate_starts();
    let (name, third_ticket) = &starts[2];
    assert_eq!(name, "A");
    assert_ne!(third_ticket.request, ticket.request);
    let server = fixture.server();
    assert_member_ticket(server, member_ticket);
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&shown));
    let candidate = server.state.outputs["A"].candidate.as_ref().unwrap();
    assert_eq!(candidate.ticket, *third_ticket);
    assert_eq!(candidate.assignment, third);
    assert!(!transactions(server, TransactionPhase::Committed).contains(&"A".to_owned()));
    assert_superseded(server, &[("A", superseded)]);
}

#[test]
fn a_clean_receipt_without_timely_reap_fails_the_waiting_revision() {
    use crate::manager::OwnedProcess;
    use crate::manager_runtime::WorkerStop;

    let mut fixture = MbbFixture::new();
    let member = running_member_ticket(fixture.server());
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture.runtime.base.hung_worker("A");
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    let mut third = fixture.runtime.base.assignment("D");
    third.output = "A".into();
    let superseded = fixture.server().rejections.owed("A").unwrap();
    let revision = set_assignment_a(fixture.server(), third.clone());
    let worker = fixture.server().candidates.get_mut("A").unwrap();
    assert_eq!(worker.stage, Stage::Retiring);
    let pid = worker.owned.id();
    let past = Instant::now() - Duration::from_secs(1);
    worker.stop = WorkerStop::Requested { kill_at: past };
    worker.deadline = Some(past);
    assert_superseded(fixture.server(), &[("A", superseded)]);
    send(
        &mut peer,
        &json!({"event":"retired", "request":ticket.request, "clean":true, "ok":true}),
    )
    .unwrap();
    OwnedProcess::with_deferred_reap_for_test(pid, || fixture.poll());

    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    let failed = [(
        "A",
        TransactionPhase::Failed,
        Some(RejectedCode::RecoveryRequired),
    )];
    assert_eq!(transaction_outcomes(server, revision), failed);
    assert_eq!(server.desired["A"], third);
    assert_eq!(server.rejections.owed("A"), None);
    assert!(server.launch_owed_for("A"));
    assert!(!server.candidates.contains_key("A"));
    assert_member_ticket(server, member);
    let [held] = server.quarantine.as_mut_slice() else {
        panic!("expected the unreaped worker in quarantine");
    };
    assert_eq!(held.ticket, ticket);
    assert_eq!(held.owned.id(), pid);
    assert_eq!(held.clean, Some(true));
    assert!(held.exit.is_none());
    wait_for_cpu_worker_exit(held);
    fixture.poll();

    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    server.settle_transactions();
    assert_eq!(transaction_outcomes(server, revision), failed);
    assert!(server.quarantine.is_empty());
    assert!(!server.output_requires_recovery("A"), "its end is proven");
    assert_eq!(server.desired["A"], third);
    assert_member_ticket(server, member);
    assert_eq!(
        seam::separate_starts().len(),
        3,
        "the wallpaper still comes"
    );
    assert_eq!(
        transaction_outcomes(server, superseded),
        [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::Superseded)
        )]
    );
}

#[test]
fn unreaped_unscoped_candidate_fails_the_waiting_revision_without_a_receipt() {
    use crate::manager::OwnedProcess;
    use crate::manager_runtime::WorkerStop;

    for desired_already_showing in [false, true] {
        let mut fixture = MbbFixture::new();
        let shown = running_assignment(fixture.server(), "A");
        let member_ticket = running_member_ticket(fixture.server());
        let (ticket, _peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
            let (worker, peer) = fixture.runtime.base.hung_worker("A");
            install_separate(fixture, "A", ticket, worker);
            peer
        });
        let wanted = if desired_already_showing {
            shown
        } else {
            let mut third = fixture.runtime.base.assignment("D");
            third.output = "A".into();
            third
        };
        let server = fixture.server();
        server.recovery.test_hold_unfenced_generation("A", ticket);
        let superseded = server.rejections.owed("A").unwrap();
        let revision = set_assignment_a(server, wanted.clone());
        assert_eq!(
            server.launches().contains(&Launch::Output("A".into())),
            !desired_already_showing
        );
        server.settle_transactions();
        assert!(transaction_outcomes(server, revision).is_empty());
        assert!(!server.recovery.fenced(ticket));
        let worker = server.candidates.get_mut("A").unwrap();
        assert_eq!(worker.stage, Stage::Retiring);
        let pid = worker.owned.id();
        let past = Instant::now() - Duration::from_secs(1);
        worker.deadline = Some(past);
        worker.stop = WorkerStop::Requested { kill_at: past };
        assert_superseded(server, &[("A", superseded)]);

        // Send the real SIGKILL while withholding its exit observation.
        for _ in 0..3 {
            OwnedProcess::with_deferred_reap_for_test(pid, || fixture.poll());
            let server = fixture.server();
            server.settle_transactions();
            server.output_owners_invariant().unwrap();
            assert_eq!(
                transaction_outcomes(server, revision),
                [(
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::RecoveryRequired)
                )]
            );
            assert_eq!(
                transaction_outcomes(server, superseded),
                [(
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::Superseded)
                )]
            );
            assert_eq!(server.rejections.owed("A"), None);
            assert_eq!(server.launch_owed_for("A"), !desired_already_showing);
            assert!(server.output_requires_recovery("A"));
            assert_eq!(server.desired["A"], wanted);
            assert_member_ticket(server, member_ticket);
            assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
            assert_eq!(seam::separate_starts().len(), 2);
            assert!(!server.candidates.contains_key("A"));
            let [held] = server.quarantine.as_slice() else {
                panic!("expected the superseded worker to remain supervised");
            };
            assert_eq!(held.ticket, ticket);
            assert_eq!(held.owned.id(), pid);
            assert!(held.stop == WorkerStop::Escalated);
            assert!(held.exit.is_none() && held.clean.is_none());
            assert!(server.recovery.has_generation(ticket.request));
        }

        let status = fixture.server().wire_status(&mut WireCache::default());
        let output = status
            .outputs
            .iter()
            .find(|output| output.name == "A")
            .unwrap();
        assert_eq!(output.stage, wlr_control::protocol::Stage::RecoveryRequired);
        assert_eq!(
            output.recovery.as_ref().map(|problem| &problem.code),
            Some(&ProblemCode::CleanupUnconfirmed)
        );

        let worker = &mut fixture.server().quarantine[0];
        wait_for_cpu_worker_exit(worker);
        assert!(!worker.exit.unwrap().success());
        for _ in 0..2 {
            fixture.poll();
            let server = fixture.server();
            server.settle_transactions();
            server.output_owners_invariant().unwrap();
            assert!(server.output_requires_recovery("A"));
            assert_eq!(server.quarantine[0].ticket, ticket);
            assert!(server.quarantine[0].exit.is_some());
            assert!(server.quarantine[0].clean.is_none());
            assert_eq!(seam::separate_starts().len(), 2);
            assert_eq!(
                transaction_outcomes(server, revision),
                [(
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::RecoveryRequired)
                )]
            );
            assert_eq!(
                transaction_outcomes(server, superseded),
                [(
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::Superseded)
                )]
            );
        }
    }
}

#[test]
fn a_candidate_stopped_before_replacement_fails_the_successor_at_the_original_deadline() {
    use crate::manager::OwnedProcess;
    use crate::manager_runtime::{RootKill, WorkerStop, stop_worker};

    for already_escalated in [false, true] {
        let mut fixture = MbbFixture::new();
        let member = running_member_ticket(fixture.server());
        let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
            let (worker, peer) = fixture.runtime.base.hung_worker("A");
            install_separate(fixture, "A", ticket, worker);
            peer
        });
        let mut wanted = fixture.runtime.base.assignment("D");
        wanted.output = "A".into();
        let server = fixture.server();
        server.recovery.test_hold_unfenced_generation("A", ticket);
        let previous = server.rejections.owed("A").unwrap();
        let worker = server.candidates.get_mut("A").unwrap();
        stop_worker(worker).unwrap();
        assert_eq!(worker.stage, Stage::Retiring);
        let pid = worker.owned.id();
        let past = Instant::now() - Duration::from_secs(1);
        worker.stop = WorkerStop::Requested { kill_at: past };
        worker.deadline = Some(past);
        if already_escalated {
            assert_eq!(
                worker.kill_overdue_root(Instant::now()),
                RootKill::Signalled
            );
            assert!(worker.deadline.is_none());
        } else {
            send(
                &mut peer,
                &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
                    "exhausted":"memory"}),
            )
            .unwrap();
            worker.observe_worker_stop();
            assert!(worker.reported_clean_exhaustion());
        }
        assert!(!worker.superseded());
        server.recovery.note(worker);

        let revision = set_assignment_a(server, wanted.clone());
        assert!(server.launch_owed_for("A"));
        assert_eq!(
            server.candidates["A"].deadline,
            (!already_escalated).then_some(past)
        );
        assert!(transaction_outcomes(server, revision).is_empty());
        assert_superseded(server, &[("A", previous)]);
        for _ in 0..3 {
            OwnedProcess::with_deferred_reap_for_test(pid, || fixture.poll());
            let server = fixture.server();
            server.settle_transactions();
            server.output_owners_invariant().unwrap();
            assert_eq!(
                transaction_outcomes(server, revision),
                [(
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::RecoveryRequired)
                )]
            );
            assert_eq!(server.rejections.owed("A"), None);
            assert!(server.launch_owed_for("A"));
            assert!(server.output_requires_recovery("A"));
            assert_eq!(server.desired["A"], wanted);
            assert_member_ticket(server, member);
            assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
            assert!(!server.candidates.contains_key("A"));
            let [held] = server.quarantine.as_slice() else {
                panic!("expected the predecessor in quarantine");
            };
            assert_eq!(held.ticket, ticket);
            assert_eq!(held.owned.id(), pid);
            assert!(held.exit.is_none());
            assert_eq!(held.reported_clean_exhaustion(), !already_escalated);
            assert!(server.recovery.has_generation(ticket.request));
            assert_eq!(seam::separate_starts().len(), 2);
        }
    }
}

#[test]
fn a_quarantined_candidate_fails_a_later_replacement_while_its_scope_is_held() {
    let mut fixture = MbbFixture::new();
    let member = running_member_ticket(fixture.server());
    fixture.server().state.outputs.get_mut("A").unwrap().pending = None;
    let (ticket, mut peer) = prepare_separate_a_with(&mut fixture, |fixture, ticket| {
        let (worker, peer) = fixture.runtime.base.hung_worker("A");
        install_separate(fixture, "A", ticket, worker);
        peer
    });
    let scopes = fixture.runtime.base.root.join("stale-scopes");
    fs::create_dir(&scopes).unwrap();
    let mut wanted = fixture.runtime.base.assignment("D");
    wanted.output = "A".into();
    let server = fixture.server();
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &scopes);
    fs::write(
        scopes.join(format!("worker-{}/cgroup.events", ticket.request)),
        b"populated 1\n",
    )
    .unwrap();
    let previous = server.rejections.owed("A").unwrap();
    send(
        &mut peer,
        &json!({"event":"cleanup-unconfirmed","request":ticket.request,"error":"worker cleanup failed"}),
    )
    .unwrap();
    fixture.poll();
    let server = fixture.server();
    assert_eq!(
        transaction_outcomes(server, previous),
        [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::ActivationFailed)
        )]
    );
    // Its scope may still tell, so nobody is asked; the wallpaper is stopped.
    assert!(server.standing_doubt("A").is_none());
    assert!(server.launch_stop("A").is_some());
    let held = server
        .candidates
        .get_mut("A")
        .expect("supervised until its exit");
    let pid = held.owned.id();

    // A changed assignment answers for its predecessor upon acceptance. The
    // old scope remains under supervision, and the change waits for it anew.
    server.recover_output("A").unwrap();
    let revision = set_assignment_a(server, wanted.clone());
    fixture.poll();
    let server = fixture.server();
    assert!(server.launch_owed_for("A"));
    assert!(transaction_outcomes(server, revision).is_empty());
    server
        .poll_owned_recovery_at(Instant::now() + Duration::from_secs(60))
        .unwrap();
    for _ in 0..3 {
        fixture.poll();
        let server = fixture.server();
        server.settle_transactions();
        server.output_owners_invariant().unwrap();
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
        assert!(server.launch_owed_for("A"));
        assert_eq!(server.desired["A"], wanted);
        assert_eq!(running_member_ticket(server), member);
        assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
        assert_eq!(server.quarantine[0].ticket, ticket);
        assert_eq!(server.quarantine[0].owned.id(), pid);
        assert!(server.recovery.has_generation(ticket.request));
        assert_eq!(seam::separate_starts().len(), 2);
    }
}

// не запускался
#[test]
fn losing_the_shared_root_requeues_the_assignment_waiting_for_stale_retirement() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let (stale_ticket, mut stale_peer) =
        prepare_separate_a_with(&mut fixture, |fixture, ticket| {
            // Delay the stale process exit until the manager has seen the root's crash.
            let (worker, peer) = fixture.runtime.base.hung_worker("A");
            install_separate(fixture, "A", ticket, worker);
            peer
        });
    let (other, other_ticket) = seam::separate_starts()[1].clone();
    let _other_peer = place_separate(&mut fixture, &other, other_ticket);
    let superseded = fixture.server().rejections.owed("A").unwrap();
    let revision = set_assignment_a(fixture.server(), shown.clone());
    let running = fixture.running;
    let server = fixture.server();
    let launch = Launch::Output("A".into());
    assert!(
        !server.launches().contains(&launch),
        "the member still shows A"
    );
    assert_eq!(server.candidates["A"].stage, Stage::Retiring);
    kill_root(server.groups.get_mut("desk").unwrap());
    server.poll_groups().unwrap();
    server
        .test_extinguish(RESTART_KEY, running, Instant::now())
        .unwrap();
    server.poll_groups().unwrap();
    assert!(!server.groups.contains_key("desk"));
    assert!(
        server
            .candidates
            .get_mut("A")
            .unwrap()
            .owned
            .try_wait()
            .unwrap()
            .is_none()
    );
    server.launch_owed(false).unwrap();
    server.settle_transactions();
    assert!(server.restart_pending("A"), "A waits for the stale process");
    assert!(committed_a(server).is_empty());
    assert_eq!(seam::separate_starts().len(), 2);

    // The pause after the crash is over.
    let later = Instant::now() + 2 * crate::restart_policy::RETRY_DELAY;
    fixture.server().test_restart(later).unwrap();
    let stale = fixture.server().candidates.get_mut("A").unwrap();
    stale.owned.force_stop_for_test();
    finish_stale_retirement(&mut fixture, stale_ticket, &mut stale_peer);
    let starts = seam::separate_starts();
    assert_eq!(starts.len(), 3, "the normal poll retries A once");
    let (name, ticket) = &starts[2];
    assert_eq!(name, "A");
    assert_ne!(ticket.request, stale_ticket.request);
    let server = fixture.server();
    assert!(!server.launches().contains(&launch));
    assert_eq!(
        server.state.outputs["A"]
            .pending
            .as_ref()
            .unwrap()
            .assignment,
        shown
    );

    let mut peer = place_separate(&mut fixture, "A", *ticket);
    for event in [
        json!({"event":"configuring","request":ticket.request,"sequence":1}),
        json!({"event":"prepared","request":ticket.request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":0}),
        json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":1}),
    ] {
        send(&mut peer, &event).unwrap();
        fixture.poll();
    }
    let server = fixture.server();
    server.settle_transactions();
    server.settle_transactions();
    assert_eq!(server.active["A"].ticket.request, ticket.request);
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&shown));
    assert_eq!(committed_a(server), [revision]);
    assert_superseded(server, &[("A", superseded)]);
}

// не запускался
#[test]
fn removing_the_reselected_assignment_detaches_the_separating_member() {
    let mut fixture = MbbFixture::new();
    let shown = running_assignment(fixture.server(), "A");
    let (ticket, mut stale_peer) = prepare_separate_a(&mut fixture);
    let superseded = fixture.server().rejections.owed("A").unwrap();
    let reselected_revision = set_assignment_a(fixture.server(), shown);
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Active, false)
    );

    let request = Request::RemoveAssignment {
        outputs: OutputSet::new(vec!["A".into()]).unwrap(),
    };
    let server = fixture.server();
    let reply = run_accepted(server, request).expect("remove assignment for A");
    let ServerFrame::Result {
        reply: Reply::Accepted {
            revision: accepted_revision,
            ..
        },
        ..
    } = reply
    else {
        panic!("expected accepted assignment removal, got {reply:?}");
    };
    assert_eq!(accepted_revision, server.revision);
    assert!(accepted_revision > reselected_revision);
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Detaching, true)
    );
    acknowledge_a_detach(&mut fixture);
    finish_stale_retirement(&mut fixture, ticket, &mut stale_peer);

    let server = fixture.server();
    assert!(!server.desired.contains_key("A"));
    assert!(!server.output_held_by_group("A"));
    assert!(server.state.outputs["A"].confirmed.is_none());
    assert_eq!(seam::separate_starts().len(), 2);
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
    assert_eq!(server.rejections.owed("A"), None);
    assert_superseded(server, &[("A", superseded), ("A", reselected_revision)]);
    assert!(committed_a(server).is_empty());
}

// не запускался
#[test]
fn enabling_shared_waits_for_the_independent_preparation_of_the_same_assignment() {
    finish_enabling_shared(false);
}

#[test]
fn enabling_shared_rolls_back_if_its_candidate_fails_after_the_independent_frame() {
    finish_enabling_shared(true);
}

fn finish_enabling_shared(reject_group: bool) {
    use crate::manager_runtime::topology::{PlannedProcess, TopologyPlan};
    use crate::manager_runtime::topology_apply::merge::seam::plan_with;
    use wlr_control::protocol::{ManagerSettings, SeparateReason};

    plan_with(|assignments, environment, _| {
        let outputs: Vec<_> = assignments.keys().cloned().collect();
        let processes: Vec<_> = if environment.shared_processes && environment.shared_capability {
            vec![PlannedProcess::Shared {
                id: "desk".into(),
                outputs,
            }]
        } else {
            outputs
                .into_iter()
                .map(|output| PlannedProcess::Separate {
                    output,
                    reason: SeparateReason::Disabled,
                })
                .collect()
        };
        TopologyPlan::from_iter(processes)
    });
    // Start without any Shared roots, using the MBB fixture to reap the merge root.
    let (runtime_peer, running_peer) = UnixStream::pair().unwrap();
    let mut fixture = MbbFixture {
        runtime: RuntimeFixture {
            base: Fixture::new(),
            group: None,
            peer: runtime_peer,
        },
        running_peer,
        running: 0,
        candidate: 0,
    };
    let base = &mut fixture.runtime.base;
    let a = base.assignment("A");
    let mut b = a.clone();
    b.output = "B".into();
    base.install(vec![a.clone(), b]);
    let (mut a_release, a_gate) = UnixStream::pair().unwrap();
    let (mut b_release, b_gate) = UnixStream::pair().unwrap();
    let (candidate, mut a_peer) = base.cpu_worker_with_exit_gate("A", a_gate);
    let (mut b_worker, mut b_peer) = base.cpu_worker_with_exit_gate("B", b_gate);
    let scopes = base.root.join("scopes");
    std::fs::create_dir(&scopes).unwrap();
    let server = &mut base.server;
    let mut settings = server.desktop.manager();
    settings.shared_processes = false;
    server.desktop.set_manager(settings).unwrap();
    server.recovery.test_capability(&scopes);
    server.enabled = ["A", "B"].map(String::from).into();
    let b_state = server.state.outputs.get_mut("B").unwrap();
    b_state.connection = crate::manager::Connection::Present;
    b_state.running = true;
    let b_ticket = server.state.reserve_group_root().unwrap();
    b_worker.ticket = b_ticket;
    server.active.insert("B".into(), b_worker);
    seam::hand_in_output_candidate(candidate);
    server.start_output_candidate(&a).unwrap();
    let request = server.candidates["A"].ticket.request;
    send(
        &mut a_peer,
        &json!({"event":"configuring", "request":request, "sequence":1}),
    )
    .unwrap();
    send(
        &mut a_peer,
        &json!({"event":"prepared", "request":request, "sequence":1,
        "width":1, "height":1, "rgba_bytes":4}),
    )
    .unwrap();
    fixture.poll();
    let server = fixture.server();
    assert_eq!(server.candidates["A"].stage, Stage::Prepared);
    let a_ticket = server.candidates["A"].ticket;
    server.output_owners_invariant().unwrap();

    let mut group_peer = supply_group_root(&mut fixture, "desk");
    let server = fixture.server();
    let before = server.revision;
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
    assert_eq!(status.revision, server.revision);
    assert!(status.revision > before);
    assert!(status.settings.shared_processes_or_default());
    let accepted = status.revision;
    server.output_owners_invariant().unwrap();
    assert_eq!(server.desired_group_of("A").as_deref(), Some("desk"));
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    assert!(server.group_candidates.is_empty());
    assert!(
        matches!(server.owners("A").preparing, Some(Owner::Independent {
        slot: IndependentSlot::Candidate, ticket,
    }) if ticket == a_ticket)
    );
    assert!(server.state.outputs["A"].candidate.is_none());

    send(
        &mut a_peer,
        &json!({"event":"first-present-submitted", "request":request,
        "sequence":1, "confirmation":0}),
    )
    .unwrap();
    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_independent_candidate_shows(server, a_ticket);
    assert!(
        server.group_candidates.is_empty(),
        "the handoff must finish first"
    );

    send(
        &mut a_peer,
        &json!({"event":"first-present-submitted", "request":request,
        "sequence":1, "confirmation":1}),
    )
    .unwrap();
    fixture.poll();
    let server = fixture.server();
    let root = server.group_candidates["desk"].worker.ticket;
    assert_eq!(server.active["A"].ticket, a_ticket);
    assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&a));
    server.settle_transactions();
    assert_eq!(server.rejections.owed("A"), Some(accepted));
    assert!(transaction_outcomes(server, accepted).is_empty());
    assert_eq!(
        server.rejections.settings_armed(),
        Some((false, ["A", "B"].map(String::from).into()))
    );

    if reject_group {
        server
            .abort_group_candidate("desk", "candidate failed before its first frame")
            .unwrap();
        server.settle_transactions();
        let rolled_back = server.revision;
        assert!(rolled_back > accepted);
        assert!(!server.desktop.manager().shared_processes);
        assert_eq!(server.desired_group_of("A"), None);
        assert!(
            matches!(server.owners("A").showing, Some(Owner::Independent {
            slot: IndependentSlot::Active, ticket,
        }) if ticket == a_ticket)
        );
        assert!(transaction_outcomes(server, accepted).is_empty());
        assert_eq!(
            transaction_outcomes(server, rolled_back),
            [
                (
                    "A",
                    TransactionPhase::Failed,
                    Some(RejectedCode::ActivationFailed)
                ),
                (
                    "B",
                    TransactionPhase::Failed,
                    Some(RejectedCode::ActivationFailed)
                ),
            ]
        );
        assert_eq!(server.rejections.owed("A"), None);
        assert_eq!(server.rejections.settings_armed(), None);
        return;
    }

    prepare_group_frames(&mut fixture, "desk", root, &mut group_peer);
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    for (name, old_ticket) in [("A", a_ticket), ("B", b_ticket)] {
        assert!(
            matches!(server.owners(name).showing, Some(Owner::Independent {
            slot: IndependentSlot::Active, ticket,
        }) if ticket == old_ticket)
        );
        assert!(matches!(
            server.owners(name).preparing,
            Some(Owner::Member {
                id: "desk",
                slot: GroupSlot::Candidate,
                ..
            })
        ));
    }

    present_group_frames(&mut fixture, "desk", root, 0, &mut group_peer);
    assert!(transaction_outcomes(fixture.server(), accepted).is_empty());
    present_group_frames(&mut fixture, "desk", root, 1, &mut group_peer);
    assert!(transaction_outcomes(fixture.server(), accepted).is_empty());
    for (peer, ticket, release) in [
        (&mut a_peer, a_ticket, &mut a_release),
        (&mut b_peer, b_ticket, &mut b_release),
    ] {
        send(
            peer,
            &json!({"event":"retired","request":ticket.request,"clean":true,"ok":true}),
        )
        .unwrap();
        release.write_all(b"x").unwrap();
    }
    fixture.poll_until("the Shared generation owns both outputs", |server| {
        server.groups.get("desk").is_some_and(|group| {
            group.worker.ticket == root
                && group
                    .members
                    .iter()
                    .all(|member| member.stage == MemberStage::Active)
        })
    });
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert!(server.recovery.has_generation(root.request));
    server.settle_transactions();
    server.settle_transactions();
    let address = &server.groups["desk"].members[0].expected.address;
    assert!(matches!(server.owners("A").showing, Some(Owner::Member {
        id: "desk", slot: GroupSlot::Running, address: owner, ..
    }) if owner == address));
    assert_eq!(
        transaction_outcomes(server, accepted),
        [
            ("A", TransactionPhase::Committed, None),
            ("B", TransactionPhase::Committed, None),
        ]
    );
    assert!(
        server
            .events
            .iter()
            .any(|event| matches!(event, Event::Transaction {
        output, revision, phase: TransactionPhase::Committed, applied: Some(Applied::FirstFrame), ..
    } if output == "A" && *revision == accepted))
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.settings_armed(), None);
}

// не запускался
#[test]
fn regrouping_the_reselected_assignment_releases_its_old_member() {
    let mut fixture = MbbFixture::new();
    let (ticket, mut stale_peer) = prepare_regrouping(&mut fixture);
    let old_pid = fixture.server().groups["desk"].worker.owned.id();
    let id = "new-desk";
    let mut peer = supply_group_root(&mut fixture, id);
    regroup_with_c(&mut fixture, id);
    assert!(
        fixture
            .server()
            .launches()
            .contains(&Launch::Group(id.into()))
    );
    assert_showing_old_a(&mut fixture, old_pid);
    assert!(!fixture.server().group_candidates.contains_key(id));

    finish_stale_retirement(&mut fixture, ticket, &mut stale_peer);
    assert_showing_old_a(&mut fixture, old_pid);
    let server = fixture.server();
    let root = server.group_candidates[id].worker.ticket;
    assert!(matches!(
        server.owners("A").preparing,
        Some(Owner::Member {
            id: "new-desk",
            slot: GroupSlot::Candidate,
            ..
        })
    ));
    assert_ne!(root.request, fixture.running);
    prepare_group_frames(&mut fixture, id, root, &mut peer);
    assert_eq!(
        fixture.server().group_candidates[id].candidate_phase,
        Some(CandidatePhase::Activating)
    );
    assert_showing_old_a(&mut fixture, old_pid);
    present_group_frames(&mut fixture, id, root, 0, &mut peer);
    assert_showing_old_a(&mut fixture, old_pid);
    present_group_frames(&mut fixture, id, root, 1, &mut peer);
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Detaching, true)
    );
    assert!(matches!(
        fixture.server().owners("A").showing,
        Some(Owner::Member {
            id: "new-desk",
            slot: GroupSlot::Candidate,
            ..
        })
    ));

    acknowledge_a_detach(&mut fixture);
    fixture.poll();
    fixture.server().output_owners_invariant().unwrap();
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::CancelledUnbound, true)
    );
    fixture.poll();
    assert_regrouped_active(&mut fixture, id, root);
    assert_eq!(fixture.server().groups["desk"].worker.owned.id(), old_pid);
    assert_eq!(
        running_member(fixture.server(), "B"),
        (MemberStage::Active, false)
    );

    let old_root = fixture.running;
    let server = fixture.server();
    kill_root(server.groups.get_mut("desk").unwrap());
    server.poll_groups().unwrap();
    server.output_owners_invariant().unwrap();
    server
        .test_extinguish(RESTART_KEY, old_root, Instant::now())
        .unwrap();
    server.output_owners_invariant().unwrap();
    fixture.poll();
    assert!(!fixture.server().groups.contains_key("desk"));
    assert_regrouped_active(&mut fixture, id, root);
}

/// The next process of `name` is a separate one, owed or started already.
fn starts_on_its_own(server: &Server, name: &str) -> bool {
    server.launches().contains(&Launch::Output(name.into()))
        || seam::separate_starts()
            .iter()
            .any(|(started, _)| started == name)
}

#[test]
fn regrouping_fails_only_the_change_whose_departing_member_times_out() {
    let mut fixture = MbbFixture::new();
    let (ticket, mut stale_peer) = prepare_regrouping(&mut fixture);
    finish_stale_retirement(&mut fixture, ticket, &mut stale_peer);
    let server = fixture.server();
    assert!(server.release_group_member("desk", "A").unwrap());
    let group = &server.groups["desk"];
    let (pid, root) = (group.worker.owned.id(), group.worker.ticket);
    let sibling = group.members[1].expected.address.clone();
    let previous = server.desired_edit();
    let previously_enabled = server.enabled.clone();
    server.revision += 1;
    let revision = server.revision;
    server.owe_transactions(&["A", "C"].map(String::from).into());

    let id = "new-desk";
    seam::assume_group_launches(true);
    regroup_with_c(&mut fixture, id);
    let server = fixture.server();
    server.arm_rejections(&previous, &previously_enabled, &["C".into()].into());
    assert!(server.rejections.armed("C"));
    let launch = Launch::Group(id.into());
    assert!(server.launches().contains(&launch));
    assert!(transaction_outcomes(server, revision).is_empty());
    let member = &mut server.groups.get_mut("desk").unwrap().members[0];
    assert_eq!(member.stage, MemberStage::Detaching);
    member.deadline = Some(Instant::now() - Duration::from_secs(1));

    for _ in 0..3 {
        fixture.poll();
        let server = fixture.server();
        server.output_owners_invariant().unwrap();
        assert!(server.output_held_by_group("A"));
        assert!(!server.launches().contains(&launch));
        assert!(!server.groups.contains_key(id));
        assert!(!server.group_candidates.contains_key(id));
        assert!(seam::launches().iter().all(|launched| launched != id));
        assert_eq!(server.rejections.owed("A"), None);
        // A's cleanup is no matter of C: it shows in a process of its own.
        assert_eq!(server.rejections.owed("C"), Some(revision));
        assert!(server.rejections.armed("C"));
        assert!(server.output_requires_recovery("A"));
        assert!(server.recovery_requirement("C").is_none());
        assert!(server.desired_group_of("C").is_none());
        assert!(starts_on_its_own(server, "C"));
        let status = server.wire_status(&mut WireCache::default());
        let c = status
            .outputs
            .iter()
            .find(|output| output.name == "C")
            .unwrap();
        assert!(c.recovery.is_none());
        assert_eq!(
            transaction_outcomes(server, revision),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::RecoveryRequired)
            )]
        );
        assert_eq!(server.groups["desk"].worker.ticket, root);
        assert_eq!(server.groups["desk"].worker.owned.id(), pid);
        assert!(matches!(server.owners("B").showing,
            Some(Owner::Member { id: "desk", address, .. }) if address == &sibling
        ));
    }
}

#[test]
fn a_waiting_group_launches_at_the_scope_proof_and_fails_at_the_deadline() {
    for expire_before_scope_proof in [false, true] {
        let mut fixture = MbbFixture::new();
        let (ticket, _peer) = prepare_regrouping(&mut fixture);
        let reselected = fixture.server().rejections.owed("A").unwrap();
        let scopes = fixture.runtime.base.root.join("stale-scopes");
        fs::create_dir(&scopes).unwrap();
        let server = fixture.server();
        server
            .recovery
            .test_hold_removable_generation("A", ticket, &scopes);
        let scope_events = scopes
            .join(format!("worker-{}", ticket.request))
            .join("cgroup.events");
        fs::write(&scope_events, b"populated 1\n").unwrap();
        let previous = server.desired_edit();
        let previously_enabled = server.enabled.clone();
        server.revision += 1;
        let revision = server.revision;
        server.owe_transactions(&["A", "C"].map(String::from).into());

        let id = "new-desk";
        let launch = Launch::Group(id.into());
        seam::assume_group_launches(true);
        regroup_with_c(&mut fixture, id);
        let worker = fixture.server().candidates.get_mut("A").unwrap();
        wait_for_cpu_worker_exit(worker);
        fixture.poll();
        let server = fixture.server();
        server.arm_rejections(&previous, &previously_enabled, &["C".into()].into());
        assert!(server.rejections.armed("A"));
        assert!(server.rejections.armed("C"));
        server.settle_transactions();
        server.output_owners_invariant().unwrap();
        assert!(server.launches().contains(&launch));
        assert!(transaction_outcomes(server, revision).is_empty());
        assert_eq!(server.quarantine[0].ticket, ticket);
        assert!(server.recovery.has_generation(ticket.request));
        assert!(matches!(
            server.owners("A").showing,
            Some(Owner::Member { id: "desk", .. })
        ));
        if expire_before_scope_proof {
            server.quarantine[0].deadline = Some(Instant::now() - Duration::from_secs(1));
        } else {
            fs::write(&scope_events, b"populated 0\n").unwrap();
        }

        if !expire_before_scope_proof {
            // The end is proven in time: the waiting launch goes ahead.
            fixture.poll();
            let server = fixture.server();
            assert!(!server.recovery.has_generation(ticket.request));
            assert!(!server.output_requires_recovery("A"));
            server.launch_owed(false).unwrap();
            assert!(transaction_outcomes(server, revision).is_empty());
            assert!(server.rejections.owes("A") && server.rejections.owes("C"));
            assert!(
                seam::launches().iter().any(|launched| launched == id)
                    || server.launches().contains(&launch)
            );
            assert!(server.launch_stop("A").cloned().is_none());
            continue;
        }

        let expected = [(
            "A",
            TransactionPhase::Failed,
            Some(RejectedCode::RecoveryRequired),
        )];
        // Scope supervision runs even when another poll path stops early.
        let late = Instant::now() + Duration::from_secs(60);
        fixture.server().poll_owned_recovery_at(late).unwrap();
        let server = fixture.server();
        server.output_owners_invariant().unwrap();
        assert!(!server.launches().contains(&launch));
        assert_eq!(transaction_outcomes(server, revision), expected);
        assert!(server.rejections.armed("A"));
        assert!(server.rejections.armed("C"));
        assert!(server.output_requires_recovery("A"));
        assert!(server.recovery.has_generation(ticket.request));
        assert_eq!(server.quarantine[0].ticket, ticket);
        fs::write(&scope_events, b"populated 0\n").unwrap();

        fixture.poll();
        let server = fixture.server();
        server.settle_transactions();
        server.output_owners_invariant().unwrap();
        assert!(!server.recovery.has_generation(ticket.request));
        assert!(
            server
                .quarantine
                .iter()
                .all(|worker| worker.ticket != ticket)
        );
        assert!(!server.output_requires_recovery("A"), "its end is proven");
        assert!(server.rejections.armed("A"));
        assert!(server.rejections.armed("C"));
        assert_eq!(transaction_outcomes(server, revision), expected);
        assert_eq!(
            transaction_outcomes(server, reselected),
            [(
                "A",
                TransactionPhase::Failed,
                Some(RejectedCode::Superseded)
            )]
        );
        assert!(!server.group_candidates.contains_key(id) && !server.groups.contains_key(id));
        assert!(seam::launches().iter().all(|launched| launched != id));
        // C waited for the process of A, not for A.
        assert!(server.rejections.owes("C"));
        assert!(starts_on_its_own(server, "C"));
        assert!(starts_on_its_own(server, "A"));
    }
}

// не запускался
#[test]
fn a_reconfigured_old_member_leaves_preparation_to_the_new_group() {
    let mut fixture = MbbFixture::new();
    let (stale, mut stale_peer) = prepare_regrouping(&mut fixture);
    super::topology_detach::bind(fixture.server(), "A");
    let id = "new-desk";
    let mut peer = supply_group_root(&mut fixture, id);
    regroup_with_c(&mut fixture, id);
    finish_stale_retirement(&mut fixture, stale, &mut stale_peer);

    let server = fixture.server();
    let candidate = &server.group_candidates[id];
    let root = candidate.worker.ticket;
    let address = candidate.members[0].expected.address.clone();
    assert_eq!(address.output, "A");
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    assert!(matches!(server.owners("A").preparing,
        Some(Owner::Member { address: owner, .. }) if owner == &address));

    reconfigure_running_a(&mut fixture);
    let server = fixture.server();
    assert_eq!(running_member(server, "A"), (MemberStage::Detaching, true));
    assert!(server.state.outputs["A"].pending.is_none());
    assert!(server.owners("A").showing.is_none());
    assert!(matches!(server.owners("A").preparing,
        Some(Owner::Member { address: owner, .. }) if owner == &address));

    prepare_group_frames(&mut fixture, id, root, &mut peer);
    present_group_frames(&mut fixture, id, root, 0, &mut peer);
    present_group_frames(&mut fixture, id, root, 1, &mut peer);
    let server = fixture.server();
    let candidate = &server.group_candidates[id];
    assert_eq!(candidate.candidate_phase, Some(CandidatePhase::RetiringOld));
    assert!(candidate.members[0].actual_confirmed);
    assert!(matches!(server.owners("A").showing,
        Some(Owner::Member { address: owner, .. }) if owner == &address));
    assert_eq!(running_member(server, "B"), (MemberStage::Active, false));
}

// не запускался
#[test]
fn retirement_of_the_previous_group_preserves_the_committed_members_state() {
    let mut fixture = MbbFixture::new();
    let unused = fixture.candidate;
    fixture
        .server()
        .abort_group_candidate("desk", "discard the fixture's unselected candidate")
        .unwrap();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-source-retired","request":unused,"clean":true}),
    )
    .unwrap();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"retired","request":unused,"clean":true,"ok":true}),
    )
    .unwrap();
    fixture.poll_until("the unused candidate retired", |server| {
        server.group_candidates.is_empty()
    });

    let id = "new-desk";
    let mut peer = supply_group_root(&mut fixture, id);
    regroup_with_c(&mut fixture, id);
    let root = fixture.server().group_candidates[id].worker.ticket;
    prepare_group_frames(&mut fixture, id, root, &mut peer);
    present_group_frames(&mut fixture, id, root, 0, &mut peer);
    present_group_frames(&mut fixture, id, root, 1, &mut peer);
    acknowledge_a_detach(&mut fixture);
    fixture.poll_until("A committed its frame in the new group", |server| {
        server.groups.get(id).is_some_and(|group| {
            group.members.iter().any(|member| {
                member.expected.address.output == "A" && member.stage == MemberStage::Active
            })
        })
    });
    assert_regrouped_active(&mut fixture, id, root);
    let server = fixture.server();
    assert!(!server.separating.contains("desk"));
    let ticket = server.groups[id].members[0].expected.address.ticket;
    assert_eq!(server.groups[id].members[0].expected.address.output, "A");
    let a = &server.state.outputs["A"];
    assert_eq!(a.connection, crate::manager::Connection::Present);
    assert!(a.running);

    let reply = run_accepted(
        server,
        Request::Stop {
            outputs: Some(OutputSet::new(vec!["B".into()]).unwrap()),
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
    let b = fixture.server().groups["desk"].members[1]
        .expected
        .address
        .ticket;
    let running = fixture.running;
    send(
        &mut fixture.running_peer,
        &json!({"event":"shared-member-unbound-cancelled","request":running,
            "output":"B","member_request":b.request,"member_connection":b.connection}),
    )
    .unwrap();
    fixture.poll_until("old root stopping", |server| server.groups["desk"].stopping);
    send(
        &mut fixture.running_peer,
        &json!({"event":"shared-source-retired","request":running,"clean":true}),
    )
    .unwrap();
    send(
        &mut fixture.running_peer,
        &json!({"event":"retired","request":running,"clean":true,"ok":true}),
    )
    .unwrap();
    fixture.poll_until("old root retired", |server| {
        !server.groups.contains_key("desk")
    });

    assert_regrouped_active(&mut fixture, id, root);
    let server = fixture.server();
    let a = &server.state.outputs["A"];
    assert_eq!(a.connection, crate::manager::Connection::Present);
    assert!(a.running);
    assert_eq!(a.confirmed.as_ref(), server.desired.get("A"));
    assert!(matches!(server.owners("A").showing,
        Some(Owner::Member { address, .. }) if address.ticket == ticket));
}

// не запускался
#[test]
fn regrouping_with_a_reused_id_waits_for_the_retiring_root() {
    let mut fixture = MbbFixture::new();
    let (ticket, mut stale_peer) = prepare_regrouping(&mut fixture);
    finish_stale_retirement(&mut fixture, ticket, &mut stale_peer);
    fixture.server().output_owners_invariant().unwrap();
    let old_root = fixture.running;
    for name in ["A", "B"] {
        let server = fixture.server();
        assert!(server.release_group_member("desk", name).unwrap());
        server.output_owners_invariant().unwrap();
    }

    let mut peer = supply_group_root(&mut fixture, "desk");
    regroup_with_c(&mut fixture, "desk");
    let launch = Launch::Group("desk".into());
    let server = fixture.server();
    assert!(
        server.launches().contains(&launch),
        "the new generation is owed"
    );
    assert_eq!(server.groups["desk"].worker.ticket.request, old_root);
    assert!(!server.group_candidates.contains_key("desk"));
    assert!(server.owners("A").showing.is_none());
    assert!(server.owners("A").preparing.is_none());
    assert!(server.launch_owed_for("A"));

    kill_root(server.groups.get_mut("desk").unwrap());
    server.poll_groups().unwrap();
    server.output_owners_invariant().unwrap();
    assert!(server.groups["desk"].crashed);
    assert!(server.launches().contains(&launch));
    assert!(server.recovery.has_output(RESTART_KEY));
    server
        .test_extinguish(RESTART_KEY, old_root, Instant::now())
        .unwrap();
    server.output_owners_invariant().unwrap();
    assert!(server.launches().contains(&launch));

    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert!(
        !server.launches().contains(&launch),
        "the normal poll launches it"
    );
    let root = server.groups["desk"].worker.ticket;
    assert_ne!(root.request, old_root);
    assert!(!server.separating.contains("desk"));
    prepare_group_frames(&mut fixture, "desk", root, &mut peer);
    present_group_frames(&mut fixture, "desk", root, 0, &mut peer);
    present_group_frames(&mut fixture, "desk", root, 1, &mut peer);
    assert_regrouped_active(&mut fixture, "desk", root);
}

#[test]
fn regrouping_when_generations_do_not_fit_detaches_before_preparation() {
    let mut fixture = MbbFixture::new();
    let (ticket, mut stale_peer) = prepare_regrouping(&mut fixture);
    fixture.runtime.base.low_memory();
    let old_root = fixture.running;
    let mut peer = supply_group_root(&mut fixture, "desk");
    regroup_with_c(&mut fixture, "desk");
    let server = fixture.server();
    assert_eq!(running_member(server, "A"), (MemberStage::Detaching, true));
    assert!(server.owners("A").showing.is_none());
    assert!(!server.group_candidates.contains_key("desk"));
    assert!(server.launches().contains(&Launch::Group("desk".into())));

    finish_stale_retirement(&mut fixture, ticket, &mut stale_peer);
    fixture.server().output_owners_invariant().unwrap();
    assert_eq!(
        fixture.server().groups["desk"].worker.ticket.request,
        old_root
    );
    fixture.withdraw_running();
    fixture.server().output_owners_invariant().unwrap();
    fixture.poll_until("the regrouped root launched", |server| {
        server.output_owners_invariant().unwrap();
        server
            .groups
            .get("desk")
            .is_some_and(|group| group.worker.ticket.request != old_root)
    });
    let root = fixture.server().groups["desk"].worker.ticket;
    prepare_group_frames(&mut fixture, "desk", root, &mut peer);
    present_group_frames(&mut fixture, "desk", root, 0, &mut peer);
    present_group_frames(&mut fixture, "desk", root, 1, &mut peer);
    assert_regrouped_active(&mut fixture, "desk", root);
}

fn prepare_regrouping(fixture: &mut MbbFixture) -> (Ticket, UnixStream) {
    fixture.server().output_owners_invariant().unwrap();
    let shown = running_assignment(fixture.server(), "A");
    let stale = prepare_separate_a(fixture);
    fixture.server().output_owners_invariant().unwrap();
    set_assignment_a(fixture.server(), shown);
    fixture.server().output_owners_invariant().unwrap();
    assert!(fixture.server().separating.contains("desk"));
    assert_eq!(
        running_member(fixture.server(), "A"),
        (MemberStage::Active, false)
    );
    stale
}

fn supply_group_root(fixture: &mut MbbFixture, id: &str) -> UnixStream {
    let scopes = fixture.runtime.base.root.join("scopes");
    let (worker, peer) = fixture.runtime.base.cpu_worker(&format!("@shared:{id}"));
    seam::hand_in_group_root(worker, scopes);
    peer
}

fn regroup_with_c(fixture: &mut MbbFixture, id: &str) {
    use crate::manager_runtime::group_edit::GroupEntry;

    let server = fixture.server();
    let previous = server.desired_edit();
    let mut next = previous.clone();
    let mut sibling = running_assignment(server, "A");
    sibling.output = "C".into();
    next.assignments.insert(sibling.output.clone(), sibling);
    next.groups
        .retain(|group| !group.members.iter().any(|name| name == "A"));
    next.groups.push(GroupEntry {
        id: id.into(),
        members: vec!["A".into(), "C".into()],
    });
    // Supply the accepted topology directly: this fixture exercises
    // reconciliation of a sibling-only edit, with no live planner facts.
    server.set_desired(&next).unwrap();
    server.enabled.insert("C".into());
    server.state.outputs.entry("C".into()).or_default();
    server.output_owners_invariant().unwrap();
    server
        .reconcile(
            &previous,
            &Intent {
                touched: ["C".to_owned()].into(),
                again: BTreeSet::new(),
                start: true,
                asked: crate::manager_runtime::attempt::Asked::Edit,
            },
            &mut BTreeMap::new(),
        )
        .unwrap();
    server.output_owners_invariant().unwrap();
}

fn assert_showing_old_a(fixture: &mut MbbFixture, pid: u32) {
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert_eq!(server.groups["desk"].worker.owned.id(), pid);
    assert_eq!(running_member(server, "A"), (MemberStage::Active, false));
    assert!(matches!(
        server.owners("A").showing,
        Some(Owner::Member {
            id: "desk",
            slot: GroupSlot::Running,
            ..
        })
    ));
}

fn preparing_group<'a>(server: &'a Server, id: &str, root: Ticket) -> &'a GroupWorker {
    server
        .group_candidates
        .get(id)
        .filter(|group| group.worker.ticket == root)
        .or_else(|| {
            server
                .groups
                .get(id)
                .filter(|group| group.worker.ticket == root)
        })
        .unwrap()
}

fn prepare_group_frames(fixture: &mut MbbFixture, id: &str, root: Ticket, peer: &mut UnixStream) {
    send(
        peer,
        &json!({"event":"shared-profile-prepared","request":root.request}),
    )
    .unwrap();
    for (index, member) in preparing_group(fixture.server(), id, root)
        .members
        .iter()
        .enumerate()
    {
        let address = &member.expected.address;
        let binding = binding(index as u64 + 11);
        let physical = binding.size.physical;
        send_member(
            peer,
            root.request,
            address,
            MemberEvent::VisualState {
                binding,
                sequence: 1,
            },
        );
        send_member(
            peer,
            root.request,
            address,
            MemberEvent::Prepared {
                binding,
                sequence: 1,
                receipt: RenderReceipt {
                    ticket: address.ticket,
                    width: physical.width,
                    height: physical.height,
                    rgba_bytes: physical.width as usize * physical.height as usize * 4,
                },
            },
        );
    }
    fixture.poll();
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert!(
        preparing_group(server, id, root)
            .members
            .iter()
            .all(|member| member.stage == MemberStage::Submitted)
    );
}

fn present_group_frames(
    fixture: &mut MbbFixture,
    id: &str,
    root: Ticket,
    confirmation: u64,
    peer: &mut UnixStream,
) {
    for (index, member) in preparing_group(fixture.server(), id, root)
        .members
        .iter()
        .enumerate()
    {
        let mut context = member.expected.current.unwrap();
        context.confirmation = confirmation;
        send_member(
            peer,
            root.request,
            &member.expected.address,
            MemberEvent::FirstPresent(SentFrame {
                context,
                lane: LaneSample {
                    lifetime: index as u64 + 11,
                    generation: 1,
                    demand: 0,
                    publication: [1, confirmation + 1],
                },
            }),
        );
    }
    fixture.poll();
    fixture.server().output_owners_invariant().unwrap();
}

fn assert_regrouped_active(fixture: &mut MbbFixture, id: &str, root: Ticket) {
    let server = fixture.server();
    server.output_owners_invariant().unwrap();
    assert!(!server.launches().contains(&Launch::Group(id.into())));
    let group = &server.groups[id];
    assert_eq!(group.worker.ticket, root);
    assert_eq!(group.worker.stage, Stage::Active);
    assert_eq!(group.members.len(), 2);
    for name in ["A", "C"] {
        let member = group
            .members
            .iter()
            .find(|member| member.expected.address.output == name)
            .unwrap();
        assert_eq!(member.stage, MemberStage::Active);
        assert!(!member.stop_requested);
        assert!(matches!(server.owners(name).showing,
            Some(Owner::Member { id: owner, slot: GroupSlot::Running, address, .. })
            if owner == id && address == &member.expected.address
        ));
    }
}

fn acknowledge_a_detach(fixture: &mut MbbFixture) {
    let ticket = running_member_ticket(fixture.server());
    send(
        &mut fixture.running_peer,
        &json!({"event":"shared-member-unbound-cancelled","request":fixture.running,
            "output":"A","member_request":ticket.request,"member_connection":ticket.connection}),
    )
    .unwrap();
}

fn prepare_separate_a(fixture: &mut MbbFixture) -> (Ticket, UnixStream) {
    prepare_separate_a_with(fixture, |fixture, ticket| {
        place_separate(fixture, "A", ticket)
    })
}

fn prepare_separate_a_with(
    fixture: &mut MbbFixture,
    place: impl FnOnce(&mut MbbFixture, Ticket) -> UnixStream,
) -> (Ticket, UnixStream) {
    seam::record_separate_starts();
    let shown = running_assignment(fixture.server(), "A");
    fixture.arm();
    let names = ["A", "B"].map(String::from);
    fixture.server().owe_transactions(&names.into());
    refuse_candidate(fixture);
    fixture.poll();
    let (name, launch_ticket) = seam::separate_starts()[0].clone();
    assert_eq!(name, "A");
    assert_ne!(&fixture.server().desired["A"], &shown);

    let mut peer = place(fixture, launch_ticket);
    let request = launch_ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
    ] {
        send(&mut peer, &event).unwrap();
    }
    fixture.poll();
    let worker = &fixture.server().candidates["A"];
    assert_eq!(worker.stage, Stage::Prepared);
    (worker.ticket, peer)
}

// Apply the accepted edit as the command core does.
fn set_assignment_a(server: &mut Server, assignment: Assignment) -> u64 {
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    let mut next = previous.clone();
    next.assignments.insert("A".into(), assignment);
    server.set_desired(&next).unwrap();
    server.revision += 1;
    let touched: BTreeSet<String> = ["A".to_owned()].into();
    server.arm_rejections(&previous, &enabled, &touched);
    server.owe_transactions(&touched);
    server
        .reconcile(
            &previous,
            &crate::manager_runtime::group_runtime::Intent {
                touched,
                again: BTreeSet::new(),
                start: true,
                asked: crate::manager_runtime::attempt::Asked::Edit,
            },
            &mut BTreeMap::new(),
        )
        .unwrap();
    server.revision
}

fn submit_stale_first_frame(fixture: &mut MbbFixture, ticket: Ticket, peer: &mut UnixStream) {
    send(
        peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":0}),
    )
    .unwrap();
    fixture.poll();
    let server = fixture.server();
    assert_eq!(server.candidates["A"].stage, Stage::Retiring);
    assert!(server.state.outputs["A"].candidate.is_none());
    assert!(!server.active.contains_key("A"));
}

fn finish_stale_retirement(fixture: &mut MbbFixture, ticket: Ticket, peer: &mut UnixStream) {
    finish_stale_retirement_with(fixture, ticket, peer, || {});
}

fn finish_stale_retirement_with(
    fixture: &mut MbbFixture,
    ticket: Ticket,
    peer: &mut UnixStream,
    after_receipt: impl FnOnce(),
) {
    send(
        peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    after_receipt();
    fixture.poll_until("the stale separate process exited", |server| {
        !server.candidates.contains_key("A")
    });
}

fn running_member_ticket(server: &Server) -> Ticket {
    server.groups["desk"]
        .members
        .iter()
        .find(|member| member.expected.address.output == "A")
        .unwrap()
        .expected
        .address
        .ticket
}

fn assert_member_ticket(server: &Server, ticket: Ticket) {
    assert_eq!(
        running_member_ticket(server),
        ticket,
        "the original Shared member stays"
    );
    assert_eq!(
        server.state.outputs["A"]
            .pending
            .as_ref()
            .map(|pending| pending.ticket),
        Some(ticket),
        "the Shared member keeps its output slot"
    );
}

/// The assignment the running member of `name` shows.
fn running_assignment(server: &Server, name: &str) -> Assignment {
    server.groups["desk"]
        .members
        .iter()
        .find(|member| member.expected.address.output == name)
        .unwrap()
        .expected
        .assignment
        .clone()
}
