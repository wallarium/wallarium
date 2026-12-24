//! `transaction` and rollback per output (decisions `shared/auto-topology`
//! transition 5, `protocol/v2-without-groups`): every output a command
//! touched owes its own terminal event and keeps its own fallback; the first
//! frame of a process settles each of its outputs with its own event; a
//! command is either refused by its answer (no events) or accepted with
//! exactly one terminal event per output (review H N1).
//!
//! Shared processes come from the fixture's internal group `desk`, and the
//! group runtime is driven through its internal API; a test that commits a
//! new intent plans it with `desk_planner` (K2a seam), which keeps A and B
//! in `desk`.
#[cfg(target_os = "linux")]
use super::mbb::MbbFixture;
use super::*;
use crate::manager_runtime::control_tests::fake_engine;
#[cfg(target_os = "linux")]
use crate::manager_runtime::group_runtime::Intent;
use crate::manager_runtime::group_runtime::Launch;
#[cfg(target_os = "linux")]
use crate::manager_runtime::group_runtime::transitions::seam;
#[cfg(target_os = "linux")]
use crate::manager_runtime::rejection::Subject;
use crate::manager_runtime::tests::{apply_request, run_accepted};
#[cfg(target_os = "linux")]
use crate::manager_runtime::topology::{PlannedProcess, TopologyPlan};
#[cfg(target_os = "linux")]
use crate::manager_runtime::topology_apply::merge::seam as plan;
#[cfg(target_os = "linux")]
use wlr_control::protocol::SeparateReason;
use wlr_control::protocol::{
    Applied, Event, OutputSet, RejectedCode, Reply, Request, ServerFrame, TransactionPhase,
};

/// The plan of the fixture: A and B share `desk` while the setting is on,
/// every other output is on its own.
#[cfg(target_os = "linux")]
pub(super) fn desk_planner() {
    plan::plan_with(|assignments, environment, _| {
        let mut processes = Vec::new();
        let mut desk = Vec::new();
        for name in assignments.keys() {
            if environment.shared_processes && (name == "A" || name == "B") {
                desk.push(name.clone());
            } else {
                processes.push(PlannedProcess::Separate {
                    output: name.clone(),
                    reason: SeparateReason::Disabled,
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
    });
}

/// The restart fixture with its healthy generation running and the group
/// capability granted.
#[cfg(target_os = "linux")]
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

/// The terminal `transaction` events queued for subscribers, as
/// `(output, phase, revision)`.
fn terminals(server: &Server) -> Vec<(String, TransactionPhase, u64)> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase,
                revision,
                ..
            } => Some((output.clone(), *phase, *revision)),
            _ => None,
        })
        .collect()
}

/// The group's first frame as the running root reports it: every member of
/// the running generation of `desk` shows.
#[cfg(target_os = "linux")]
fn group_first_frame(server: &mut Server) {
    server.test_group_first_frame("desk");
}

fn transaction_events(server: &Server) -> Vec<&Event> {
    server
        .events
        .iter()
        .filter(|event| matches!(event, Event::Transaction { .. }))
        .collect()
}

fn superseded(output: &str, before: u64, after: u64) -> Event {
    Event::Transaction {
        output: output.to_owned(),
        phase: TransactionPhase::Failed,
        revision: before,
        message: Some(format!("superseded by a newer change (revision {after})")),
        code: Some(RejectedCode::Superseded),
        applied: None,
    }
}

fn accepted_revision(server: &mut Server, request: Request) -> u64 {
    let frame = run_accepted(server, request).expect("accepted command");
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = frame
    else {
        panic!("expected accepted reply, got {frame:?}");
    };
    revision
}

fn set_assignment(server: &mut Server, assignment: &Assignment) -> u64 {
    let wire = assignment.to_wire();
    accepted_revision(server, Request::set_assignment(wire).unwrap())
}

/// Two accepted assignments to a waiting output each get their own outcome.
#[test]
fn a_second_set_assignment_ends_the_first_before_its_own_first_frame() {
    let mut fixture = super::super::tests::Fixture::new();
    let first = fixture.assignment("A");
    let mut second = fixture.assignment("A-next");
    second.output = "A".into();
    fixture.server.engine = fake_engine(&fixture.root);
    let server = &mut fixture.server;

    let first_revision = set_assignment(server, &first);
    assert_eq!(server.rejections.owed("A"), Some(first_revision));
    assert!(transaction_events(server).is_empty());
    let second_revision = set_assignment(server, &second);
    assert!(second_revision > first_revision);
    let ended = superseded("A", first_revision, second_revision);
    assert_eq!(transaction_events(server), [&ended]);
    assert_eq!(server.rejections.owed("A"), Some(second_revision));
    assert_eq!(server.desired.get("A"), Some(&second));
    assert!(server.rejections.armed("A"));
    assert!(server.rejections.wire("A").is_none());

    // Report the newer assignment's first frame through the production hook.
    server.assignment_committed("A", &second);
    server.settle_transactions();
    let shown = Event::Transaction {
        output: "A".into(),
        phase: TransactionPhase::Committed,
        revision: second_revision,
        message: None,
        code: None,
        applied: Some(Applied::FirstFrame),
    };
    assert_eq!(transaction_events(server), [&ended, &shown]);
    assert_eq!(server.rejections.owed("A"), None);
}

/// Stopping or removing a waiting output ends only the assignment's debt.
#[test]
fn a_stop_or_remove_assignment_ends_the_previous_debt() {
    let outputs = OutputSet::one("A").unwrap();
    for command in [
        Request::Stop {
            outputs: Some(outputs.clone()),
        },
        Request::RemoveAssignment { outputs },
    ] {
        let mut fixture = super::super::tests::Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.server.engine = fake_engine(&fixture.root);
        let server = &mut fixture.server;

        let first = set_assignment(server, &assignment);
        assert_eq!(server.rejections.owed("A"), Some(first));
        assert!(transaction_events(server).is_empty());
        let stopped = accepted_revision(server, command);
        assert!(stopped > first);
        let ended = superseded("A", first, stopped);
        assert_eq!(transaction_events(server), [&ended]);
        assert_eq!(server.rejections.owed("A"), None);
        assert!(server.rejections.wire("A").is_none());
        server.assignment_committed("A", &assignment);
        server.settle_transactions();
        assert_eq!(transaction_events(server), [&ended]);
    }
}

/// Transition 5: two outputs of one Shared process owe events for different
/// accepted revisions; the process's first frame ends each with its own
/// event, `output` = that monitor, each with the revision of its own change.
#[cfg(target_os = "linux")]
#[test]
fn a_shared_first_frame_settles_each_output_with_its_own_revision() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    server.owe_transactions(&["A".to_owned()].into());
    let first = server.revision;
    server.revision += 1;
    server.owe_transactions(&["B".to_owned()].into());
    let second = server.revision;
    server.events = Default::default();
    group_first_frame(server);
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Committed, first),
            ("B".to_owned(), TransactionPhase::Committed, second),
        ]
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);
}

/// Review H N3: a generation that shows an older assignment than the one an
/// output owes its event for settles nothing for that output: the owed
/// change's own generation follows.
#[cfg(target_os = "linux")]
#[test]
fn a_shared_first_frame_of_an_older_assignment_settles_nothing() {
    let mut fixture = running();
    let other = fixture.base.assignment("C").project;
    let server = &mut fixture.base.server;
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    let mut next = previous.clone();
    for name in ["A", "B"] {
        next.assignments.get_mut(name).unwrap().project = other.clone();
    }
    server.set_desired(&next).unwrap();
    server.arm_rejections(&previous, &enabled, &["A", "B"].map(String::from).into());
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let owed = server.revision;
    server.events = Default::default();
    // The running generation still shows the previous wallpaper.
    group_first_frame(server);
    assert!(terminals(server).is_empty(), "{:?}", terminals(server));
    for name in ["A", "B"] {
        assert_eq!(
            server.rejections.owed(name),
            Some(owed),
            "{name} still owes"
        );
        assert!(server.rejections.armed(name), "{name} keeps its fallback");
    }
}

/// Review H N2: the first frame of an independent output that shows an
/// older assignment than its saved one keeps the fallback and the owed
/// event of the newer change.
#[test]
fn an_independent_first_frame_of_an_older_assignment_keeps_the_fallback() {
    let mut fixture = super::super::tests::Fixture::new();
    let old = fixture.assignment("CPU-1");
    fixture.install(vec![old.clone()]);
    fixture.server.enabled.insert("CPU-1".into());
    let mut next = fixture.assignment("CPU-1-next");
    next.output = "CPU-1".into();
    let server = &mut fixture.server;
    // CPU-1 shows `old` (confirmed); `next` is saved, armed and owed.
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    server.desired.insert("CPU-1".into(), next);
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &enabled, &["CPU-1".to_owned()].into());
    server.owe_transactions(&["CPU-1".to_owned()].into());
    server.events = Default::default();
    let shown = server.state.outputs["CPU-1"].confirmed.clone().unwrap();
    server.assignment_committed("CPU-1", &shown);
    assert!(terminals(server).is_empty(), "{:?}", terminals(server));
    assert!(server.rejections.armed("CPU-1"), "the fallback stays armed");
    assert!(server.rejections.owed("CPU-1").is_some());
}

/// Superseding a make-before-break candidate emits one `failed` per output
/// for the older revision. The newer wallpaper's first frame emits one
/// `committed` per output for the newer revision.
#[cfg(target_os = "linux")]
#[test]
fn a_superseded_candidate_ends_each_older_debt() {
    desk_planner();
    let mut fixture = MbbFixture::new();
    fixture.arm();
    let newer = fixture.runtime.base.assignment("D").project;
    let server = fixture.server();
    let outputs = ["A", "B"].map(String::from).into();
    server.owe_transactions(&outputs);
    let previous_revision = server.revision;
    server.events = Default::default();
    server.owe_transactions(&outputs);
    assert!(transaction_events(server).is_empty(), "same revision");
    let mut next = server.desired_edit();
    for name in ["A", "B"] {
        next.assignments.get_mut(name).unwrap().project = newer.clone();
    }
    let enabled = server.enabled.clone();
    server
        .commit_desired(
            &next,
            enabled,
            &Intent {
                touched: outputs,
                again: BTreeSet::new(),
                start: true,
                asked: crate::manager_runtime::attempt::Asked::Edit,
                chosen: BTreeSet::new(),
            },
        )
        .expect("a newer candidate is owed");
    assert_eq!(
        seam::retirements(),
        [(
            "desk".to_owned(),
            "superseded by a newer command".to_owned()
        )]
    );
    let accepted = server.revision;
    let failed_a = superseded("A", previous_revision, accepted);
    let failed_b = superseded("B", previous_revision, accepted);
    assert_eq!(transaction_events(server), [&failed_a, &failed_b]);
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(accepted));
    }
    assert!(server.launches().contains(&Launch::Group("desk".into())));
    // The newer wallpaper's generation shows: one committed per output.
    let mut shown = server.groups.remove("desk").unwrap();
    for member in &mut shown.members {
        member.expected.assignment.project = newer.clone();
    }
    shown.specification.members = shown
        .members
        .iter()
        .map(|member| member.expected.assignment.clone())
        .collect();
    server.groups.insert("desk".into(), shown);
    server.group_candidates.clear();
    group_first_frame(server);
    let mut events = terminals(server);
    events.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Failed, previous_revision),
            ("B".to_owned(), TransactionPhase::Failed, previous_revision),
            ("A".to_owned(), TransactionPhase::Committed, accepted),
            ("B".to_owned(), TransactionPhase::Committed, accepted),
        ]
    );
}

/// Review G N8: the running generation dies while the candidate of the new
/// wallpaper prepares. That failure is the old wallpaper's: the new one is
/// not rejected, nothing is rolled back and no `failed` is sent for it.
#[cfg(target_os = "linux")]
#[test]
fn the_old_generation_dying_during_the_candidate_does_not_reject_the_new_wallpaper() {
    let mut fixture = MbbFixture::new();
    let other = fixture.arm();
    let server = fixture.server();
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let saved = server.desired.clone();
    server.events = Default::default();
    // The old generation never got to permit its sound (a restart of it
    // that had not shown yet), then its root dies.
    let running = server.groups.get_mut("desk").unwrap();
    running.worker.stage = Stage::Prepared;
    kill_root(running);
    let _ = server.poll();
    assert_eq!(server.desired, saved, "the new wallpaper stays saved");
    assert!(server.desired.values().all(|a| a.project == other));
    assert!(
        !terminals(server)
            .iter()
            .any(|(_, phase, _)| *phase == TransactionPhase::Failed),
        "{:?}",
        terminals(server)
    );
    for name in ["A", "B"] {
        assert!(server.rejections.armed(name), "{name} keeps its fallback");
        assert!(server.rejections.owed(name).is_some(), "{name} still owes");
    }
}

/// A launch owed by a command that fails to start ends each of its outputs'
/// changes `failed`, and the command is not answered with an error on top
/// (review H N1): here the group's runtime marker cannot be saved.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_group_launch_inside_a_command_is_failed_events_not_an_error() {
    let mut fixture = running();
    let mut first = fixture.group.take().unwrap();
    kill_root(&mut first);
    let server = &mut fixture.base.server;
    server
        .test_extinguish(RESTART_KEY, first.worker.ticket.request, Instant::now())
        .unwrap();
    let mut gone = server.groups.remove("desk").unwrap();
    kill_root(&mut gone);
    server
        .test_extinguish(RESTART_KEY, gone.worker.ticket.request, Instant::now())
        .unwrap();
    for name in ["A", "B"] {
        server.state.cancel(name);
    }
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let accepted = server.revision;
    server.events = Default::default();
    server.uncertain = true;
    server
        .launch_owed(true)
        .expect("a failed launch after accept is its outputs' failed events");
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Failed, accepted),
            ("B".to_owned(), TransactionPhase::Failed, accepted),
        ]
    );
}

/// Review H N1: an accepted `apply` whose launch fails is answered
/// `accepted`; the failure is the output's one `failed` event.
#[test]
fn an_independent_launch_failing_after_accept_is_one_failed_not_an_error() {
    let mut fixture = super::super::tests::Fixture::new();
    fixture.install(Vec::new());
    // An engine that cannot be executed: the worker launch fails.
    let path = fixture.root.join("not-an-engine");
    fs::write(&path, b"not executable").unwrap();
    fixture.server.engine = File::open(&path).unwrap();
    // Two outputs in one command: the first
    // failure leaves no other output's debt behind.
    let first = fixture.assignment("CPU-1");
    let second = fixture.assignment("CPU-2");
    let revision = fixture.server.revision;
    let server = &mut fixture.server;
    let result = run_accepted(server, apply_request(&[first, second], None, None));
    assert!(server.revision > revision, "accepted");
    result.expect("the launch failure is an event, not the answer");
    let accepted = server.revision;
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("CPU-1".to_owned(), TransactionPhase::Failed, accepted),
            ("CPU-2".to_owned(), TransactionPhase::Failed, accepted),
        ]
    );
}

/// Review H N21: a new assignment of an output whose wallpaper requires
/// recovery replaces it, whatever process the output runs in; the same
/// assignment again still needs `recover`.
#[test]
fn a_new_assignment_clears_recovery_of_an_independent_output() {
    use wlr_control::protocol::ErrorCode;
    let mut fixture = super::super::tests::Fixture::new();
    let old = fixture.assignment("CPU-1");
    fixture.install(vec![old.clone()]);
    fixture.server.enabled.insert("CPU-1".into());
    fixture
        .server
        .test_stop(
            "CPU-1",
            wlr_control::protocol::ProblemCode::ActivationFailed,
            "test: failed before its first frame",
        )
        .unwrap();
    let path = fixture.root.join("not-an-engine");
    fs::write(&path, b"not executable").unwrap();
    fixture.server.engine = File::open(&path).unwrap();
    let revision = fixture.server.revision;
    let error = run_accepted(
        &mut fixture.server,
        apply_request(&[old], Some("CPU-1"), None),
    )
    .expect_err("the same wallpaper still needs recover");
    assert_eq!(code(&fixture.server, &error), ErrorCode::RecoveryRequired);
    assert_eq!(fixture.server.revision, revision, "nothing saved");
    let mut next = fixture.assignment("CPU-1-next");
    next.output = "CPU-1".into();
    let result = run_accepted(
        &mut fixture.server,
        apply_request(std::slice::from_ref(&next), Some("CPU-1"), None),
    );
    if let Err(error) = &result {
        assert_ne!(
            code(&fixture.server, error),
            ErrorCode::RecoveryRequired,
            "{error:#}"
        );
    }
    assert!(fixture.server.revision > revision, "accepted: {result:?}");
    assert_eq!(fixture.server.desired["CPU-1"], next);
}

/// Review H N24: a command whose reconcile fails after its intent was saved
/// (here an independent owner of an output a Shared process takes over
/// cannot be stopped) is answered `accepted`, and every output it touched
/// either still has its launch owed (its event follows) or got exactly one
/// terminal event: no debt is left without a way to end it.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_reconcile_leaves_no_output_without_its_terminal_event() {
    let mut fixture = running();
    let c = fixture.base.assignment("C");
    let (worker, peer) = fixture.base.cpu_worker("C");
    drop(peer); // Its control channel is gone: the stop cannot be sent.
    let server = &mut fixture.base.server;
    let mut d = c.clone();
    d.output = "D".into();
    let mut next = server.desired_edit();
    next.assignments.insert("C".into(), c.clone());
    next.assignments.insert("D".into(), d);
    let previous_c = next.clone();
    server.set_desired(&previous_c).unwrap();
    server.state.outputs.entry("C".into()).or_default();
    server.state.outputs.entry("D".into()).or_default();
    server.enabled.extend(["C".to_owned(), "D".to_owned()]);
    server.active.insert("C".into(), worker);
    server.persist(None, true).unwrap();
    // C and D now share a process: the plan's internal group `cd`.
    next.groups
        .push(crate::manager_runtime::group_edit::GroupEntry {
            id: "cd".into(),
            members: vec!["C".into(), "D".into()],
        });
    let enabled = server.enabled.clone();
    server.events = Default::default();
    let result = server.commit_desired(
        &next,
        enabled,
        &Intent {
            touched: ["C", "D"].map(String::from).into(),
            again: BTreeSet::new(),
            start: true,
            asked: crate::manager_runtime::attempt::Asked::Edit,
            chosen: BTreeSet::new(),
        },
    );
    result.expect("accepted: the failure is per output, not the answer");
    let events = terminals(server);
    for name in ["C", "D"] {
        let ended = events.iter().filter(|(output, ..)| output == name).count();
        let pending = server.rejections.owed(name).is_some();
        let launch = server.launches().contains(&Launch::Group("cd".into()));
        assert!(
            (ended == 1 && !pending) || (ended == 0 && pending && launch),
            "{name}: events {events:?}, owed {pending}, launch {launch}"
        );
    }
}

/// `set-settings` (decision `protocol/v2-without-groups`): the outputs whose
/// process changes are those whose Shared process differs, nobody else.
#[cfg(target_os = "linux")]
#[test]
fn a_settings_change_touches_only_outputs_whose_process_changes() {
    let fixture = running();
    let server = &fixture.base.server;
    let shared = server.desired_edit();
    let mut separate = shared.clone();
    separate.groups.clear();
    let changed = super::super::rejection::process_changes(&shared, &separate, &server.enabled);
    assert_eq!(changed, ["A", "B"].map(String::from).into());
    assert!(super::super::rejection::process_changes(&shared, &shared, &server.enabled).is_empty());
}

/// Transition 5 with the setting (decision `protocol/v2-without-groups`):
/// the Shared process a `set-settings` made fails before its first frame;
/// the fallback is the previous `shared_processes`, saved again, and each of
/// its outputs ends with one `failed` of the rollback's revision.
#[cfg(target_os = "linux")]
#[test]
fn a_shared_process_from_the_setting_failing_restores_the_previous_setting() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let mut manager = server.desktop.manager();
    manager.shared_processes = true;
    server.desktop.set_manager(manager).unwrap();
    server.persist(None, true).unwrap();
    server.arm_shared_processes_rejection(false, true, ["A", "B"].map(String::from).into());
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.events = Default::default();
    assert!(
        server
            .reject_assignment(
                &Subject::Group("desk".into()),
                RejectedCode::ActivationTimeout,
                "test"
            )
            .unwrap(),
        "the previous setting is saved again"
    );
    assert!(!server.desktop.manager().shared_processes);
    assert!(server.rejections.settings_armed().is_none());
    let rollback = server.revision;
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Failed, rollback),
            ("B".to_owned(), TransactionPhase::Failed, rollback),
        ]
    );
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], rollback);
}

/// An independent output CPU-1 whose saved assignment `next` replaced
/// `old`, armed and owed, with the candidate of `next` preparing past its
/// deadline (it fails on the next poll). `shown`: the previous wallpaper's
/// process still runs. Returns the accepted revision and `next`.
fn independent_change_failing(
    fixture: &mut super::super::tests::Fixture,
    shown: bool,
) -> (u64, Assignment) {
    let old = fixture.assignment("CPU-1");
    fixture.install(vec![old.clone()]);
    fixture.server.enabled.insert("CPU-1".into());
    if shown {
        let (worker, peer) = fixture.cpu_worker("CPU-1");
        std::mem::forget(peer);
        fixture.server.active.insert("CPU-1".into(), worker);
    }
    let mut next = fixture.assignment("CPU-1-next");
    next.output = "CPU-1".into();
    let server = &mut fixture.server;
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    server.desired.insert("CPU-1".into(), next.clone());
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &enabled, &["CPU-1".to_owned()].into());
    server.owe_transactions(&["CPU-1".to_owned()].into());
    let accepted = server.revision;
    let ticket = server.state.begin(next.clone(), Instant::now()).unwrap();
    let (mut candidate, peer) = fixture.cpu_worker("CPU-1");
    std::mem::forget(peer);
    candidate.ticket = ticket;
    candidate.stage = Stage::Preparing;
    candidate.deadline = Some(Instant::now() - Duration::from_secs(1));
    fixture.server.candidates.insert("CPU-1".into(), candidate);
    fixture.server.events = Default::default();
    (accepted, next)
}

/// The rollback restores the intent regardless of what is displayed at the refusal.
/// The previous wallpaper's process already died (its restart waits in the backoff):
/// the previous assignment is saved again under a new revision, the change
/// ends with one `failed` of that revision and `last_rejected`, and the
/// previous assignment then lives by its own recovery policy — the refused
/// candidate does not block its restart.
#[test]
fn a_rollback_restores_the_intent_when_the_previous_process_died() {
    let mut fixture = super::super::tests::Fixture::new();
    let (accepted, next) = independent_change_failing(&mut fixture, false);
    let previous = fixture.server.state.outputs["CPU-1"]
        .confirmed
        .clone()
        .expect("the previous assignment was shown");
    let server = &mut fixture.server;
    // The previous process died before the change: its restart is due after
    // the backoff.
    server.desired.insert("CPU-1".into(), previous.clone());
    server.test_failed("CPU-1", Instant::now());
    assert!(server.test_restarts("CPU-1"));
    server.desired.insert("CPU-1".into(), next.clone());
    let chosen = crate::manager_runtime::topology_refusals::refusal_key(&next);
    server.attempts_of("CPU-1").unwrap().choose(chosen);
    let _ = server.poll();
    if let Some(candidate) = server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    assert_ne!(server.desired["CPU-1"], next);
    assert_eq!(server.desired["CPU-1"], previous, "the intent is restored");
    let rollback = server.revision;
    assert!(rollback > accepted);
    assert_eq!(
        terminals(server),
        [("CPU-1".to_owned(), TransactionPhase::Failed, rollback)]
    );
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert!(status.outputs[0].last_rejected.is_some());
    assert!(
        server.test_restarts("CPU-1"),
        "the previous assignment restarts by its own policy"
    );
}

/// A rollback before the first frame is a newer intent than the rejected
/// change: `intent.json` never holds the rejected assignment after the
/// previous one and ends with the previous one, however the writer
/// batches the install, the change and the rollback.
#[test]
fn rollback_writes_the_previous_assignment_after_the_rejected_one() {
    use crate::manager_runtime::intent::tests::{probed, project_of};

    let mut fixture = super::super::tests::Fixture::new();
    let directory = fixture.root.join("intent");
    let (intent, probes) = probed(&directory, true, None);
    fixture.server.intent = Some(intent);
    fixture.server.intent_restored = true;
    let (_, next) = independent_change_failing(&mut fixture, false);
    let previous = fixture.server.state.outputs["CPU-1"]
        .confirmed
        .clone()
        .expect("the previous assignment was saved");
    let server = &mut fixture.server;
    server.test_failed("CPU-1", Instant::now());
    let _ = server.poll();
    if let Some(candidate) = server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    assert_eq!(server.desired["CPU-1"], previous, "the intent is restored");
    // Enough for every write the writer can still be handed.
    for _ in 0..4 {
        probes.release();
    }

    let written: Vec<_> = probes
        .writes(server.intent.as_ref().unwrap())
        .into_iter()
        .map(|(_, bytes)| project_of(&bytes))
        .collect();
    let previous = json!(previous.project);
    let next = json!(next.project);
    assert_ne!(next, previous);
    assert_eq!(written.last(), Some(&previous), "{written:?}");
    assert!(
        !written
            .windows(2)
            .any(|pair| pair[0] == previous && pair[1] == next),
        "the rejected assignment is written after the previous one: {written:?}"
    );
    let saved = std::fs::read(directory.join("intent.json")).unwrap();
    assert_eq!(project_of(&saved), previous);
}

/// Review K3 B5: the first frame after a rollback keeps the one failed
/// event and the rejection of the candidate.
#[test]
fn a_restart_after_a_rollback_keeps_the_single_failed() {
    let mut fixture = super::super::tests::Fixture::new();
    let (accepted, _) = independent_change_failing(&mut fixture, false);
    let server = &mut fixture.server;
    server.test_failed("CPU-1", Instant::now());
    let _ = server.poll();
    if let Some(candidate) = server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    let rollback = server.revision;
    assert!(rollback > accepted, "the previous assignment was restored");
    assert_eq!(server.rejections.owed("CPU-1"), None);

    // Simulate the restarted previous assignment reaching its first frame.
    server.state.outputs.get_mut("CPU-1").unwrap().confirmed =
        Some(server.desired["CPU-1"].clone());
    let shown = server.state.outputs["CPU-1"].confirmed.clone().unwrap();
    server.assignment_committed("CPU-1", &shown);

    assert_eq!(
        terminals(server),
        [("CPU-1".to_owned(), TransactionPhase::Failed, rollback)]
    );
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert!(status.outputs[0].last_rejected.is_some());
}

/// Review K3 B5: an automatic restart of an already settled assignment
/// has no terminal event to send.
#[test]
fn a_restart_after_a_crash_sends_no_event() {
    let mut fixture = super::super::tests::Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.enabled.insert("CPU-1".into());
    assert_eq!(server.rejections.owed("CPU-1"), None);
    server.events = Default::default();

    let shown = server.state.outputs["CPU-1"].confirmed.clone().unwrap();
    server.assignment_committed("CPU-1", &shown);

    let events = terminals(server);
    assert!(events.is_empty(), "{events:?}");
}

/// The same change while the previous wallpaper still shows: rolled back,
/// one `failed` with the rollback's revision.
#[test]
fn a_rollback_to_a_shown_wallpaper_keeps_it() {
    let mut fixture = super::super::tests::Fixture::new();
    let (accepted, next) = independent_change_failing(&mut fixture, true);
    let server = &mut fixture.server;
    let _ = server.poll();
    if let Some(candidate) = server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    assert_ne!(server.desired["CPU-1"], next, "rolled back");
    let events = terminals(server);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].1, TransactionPhase::Failed);
    assert!(events[0].2 > accepted);
}

/// A change that waited for the previous owner's
/// retirement (a deferred `apply`, or one accepted during the backoff)
/// launches from the restart path; a launch that fails there ends the change
/// with exactly one `failed`. U2: an unrecovered `last_error` does not hold
/// that launch back: it is the user's change, not an automatic restart.
#[cfg(target_os = "linux")]
#[test]
fn a_deferred_launch_that_fails_ends_its_change_failed() {
    for last_error in [false, true] {
        let mut fixture = super::super::tests::Fixture::new();
        let assignment = fixture.assignment("CPU-1");
        fixture.install(vec![assignment]);
        let root = fixture.root.clone();
        let server = &mut fixture.server;
        server.enabled.insert("CPU-1".into());
        // The synthetic capability refuses every kernel operation: the
        // launch fails at its admission.
        server.recovery.test_capability(&root);
        let now = Instant::now();
        server.test_failed("CPU-1", now);
        server.owe_transactions(&["CPU-1".to_owned()].into());
        let accepted = server.revision;
        if last_error {
            server.last_error = Some(wlr_control::protocol::Problem::new(
                wlr_control::protocol::ProblemCode::InternalError,
                "test: an unrelated manager error",
            ));
        }
        server.events = Default::default();
        let _ = server.test_restart(now + Duration::from_secs(3600));
        assert_eq!(
            terminals(server),
            [("CPU-1".to_owned(), TransactionPhase::Failed, accepted)],
            "last_error: {last_error}"
        );
    }
}

/// A launch or content failure is local to its output. It must not set a manager-wide
/// `last_error` that refuses commands on the others. A's owed launch fails (here the deferred path of
/// the manager loop): A ends `failed`, and the next command on the healthy
/// B is accepted.
#[test]
fn a_failed_launch_of_one_output_does_not_block_another() {
    use wlr_control::protocol::ErrorCode;
    let mut fixture = super::super::tests::Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a, b]);
    let (worker, peer) = fixture.cpu_worker("B");
    std::mem::forget(peer);
    let path = fixture.root.join("not-an-engine");
    fs::write(&path, b"not executable").unwrap();
    let server = &mut fixture.server;
    server.engine = File::open(&path).unwrap();
    server.active.insert("B".into(), worker);
    server.enabled.extend(["A".to_owned(), "B".to_owned()]);
    server.owe_transactions(&["A".to_owned()].into());
    let accepted = server.revision;
    server.events = Default::default();
    server.launch_owed(false).unwrap();
    assert_eq!(
        terminals(server),
        [("A".to_owned(), TransactionPhase::Failed, accepted)]
    );
    assert!(server.last_error.is_none(), "{:?}", server.last_error);
    let mut next = fixture.assignment("B-next");
    next.output = "B".into();
    let revision = fixture.server.revision;
    let result = run_accepted(
        &mut fixture.server,
        apply_request(std::slice::from_ref(&next), Some("B"), None),
    );
    if let Err(error) = &result {
        assert_ne!(
            code(&fixture.server, error),
            ErrorCode::RecoveryRequired,
            "{error:#}"
        );
    }
    assert!(fixture.server.revision > revision, "B accepted: {result:?}");
}

/// `running()` with `shared_processes` on and its `set-settings` fallback
/// (previous: off) armed for A and B.
#[cfg(target_os = "linux")]
fn settings_armed() -> RuntimeFixture {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let mut manager = server.desktop.manager();
    manager.shared_processes = true;
    server.desktop.set_manager(manager).unwrap();
    server.persist(None, true).unwrap();
    server.arm_shared_processes_rejection(false, true, ["A", "B"].map(String::from).into());
    fixture
}

/// Review K3 B3: a refusal of another output's change leaves the
/// `shared_processes` fallback of A and B armed.
#[cfg(target_os = "linux")]
#[test]
fn a_foreign_refusal_keeps_the_settings_fallback() {
    let mut fixture = settings_armed();
    let server = &mut fixture.base.server;
    assert!(
        !server
            .reject_outputs(&["C".to_owned()], RejectedCode::ActivationFailed, "test")
            .unwrap()
    );
    assert_eq!(
        server.rejections.settings_armed(),
        Some((false, ["A", "B"].map(String::from).into()))
    );
    assert!(server.desktop.manager().shared_processes);
}

/// Review K3 B3: the first frame of the processes the setting changed
/// settles its fallback; a later failure of that process does not roll the
/// long accepted setting back.
#[cfg(target_os = "linux")]
#[test]
fn a_first_frame_settles_the_settings_fallback() {
    let mut fixture = settings_armed();
    let server = &mut fixture.base.server;
    // Accepting the setting also owes a terminal event on each affected output.
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.test_group_first_frame("desk");
    assert_eq!(server.rejections.settings_armed(), None);
    assert!(
        !server
            .reject_assignment(
                &Subject::Group("desk".into()),
                RejectedCode::ActivationFailed,
                "late"
            )
            .unwrap()
    );
    assert!(
        server.desktop.manager().shared_processes,
        "the setting stays"
    );
}

/// Review K3 B5: a Shared first frame without an owed event keeps the
/// settings fallback armed for every output.
#[cfg(target_os = "linux")]
#[test]
fn a_shared_first_frame_without_debt_keeps_the_settings_fallback() {
    let mut fixture = settings_armed();
    let server = &mut fixture.base.server;
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);

    server.test_group_first_frame("desk");

    assert_eq!(
        server.rejections.settings_armed(),
        Some((false, ["A", "B"].map(String::from).into()))
    );
    assert!(terminals(server).is_empty(), "{:?}", terminals(server));
}

/// Review K3 B1: a new assignment of an independent output whose previous
/// worker's cleanup is unconfirmed (in quarantine; a Web output or one
/// without the delegated capability has no scope to defer on) is accepted,
/// and its launch waits for that worker like any owed launch: no second
/// owner next to the unconfirmed one. Once it is gone, the launch runs and
/// the change ends with exactly one terminal event.
#[test]
fn a_new_assignment_waits_for_an_unconfirmed_previous_worker() {
    let mut fixture = super::super::tests::Fixture::new();
    let old = fixture.assignment("A");
    fixture.install(vec![old]);
    let (mut held, peer) = fixture.cpu_worker("A");
    std::mem::forget(peer);
    held.stage = Stage::CleanupUnconfirmed;
    let path = fixture.root.join("not-an-engine");
    fs::write(&path, b"not executable").unwrap();
    let server = &mut fixture.server;
    server.engine = File::open(&path).unwrap();
    server.enabled.insert("A".into());
    server.quarantine.push(held);
    server
        .test_stop(
            "A",
            wlr_control::protocol::ProblemCode::CleanupUnconfirmed,
            "test: cleanup unconfirmed",
        )
        .unwrap();
    let mut next = fixture.assignment("A-next");
    next.output = "A".into();
    let revision = fixture.server.revision;
    let server = &mut fixture.server;
    let result = run_accepted(
        server,
        apply_request(std::slice::from_ref(&next), Some("A"), None),
    );
    assert!(server.revision > revision, "accepted: {result:?}");
    let accepted = server.revision;
    assert!(!server.candidates.contains_key("A"), "no second owner");
    assert!(server.launches().contains(&Launch::Output("A".into())));
    assert!(terminals(server).is_empty(), "{:?}", terminals(server));
    assert_eq!(server.rejections.owed("A"), Some(accepted));
    // The previous worker's retirement is confirmed: the launch runs (and
    // fails at the fixture's engine), ending the change once.
    let mut gone = server.quarantine.remove(0);
    gone.owned.force_stop_for_test();
    server.launch_owed(false).unwrap();
    assert_eq!(
        terminals(server),
        [("A".to_owned(), TransactionPhase::Failed, accepted)]
    );
}

/// Review K3 NB1: one refused process, A rolled back and B owing an event
/// without a fallback of its own (its change did not replace an
/// assignment): A's `failed` carries the rollback's revision, B's the
/// accepted revision R of its own debt.
#[cfg(target_os = "linux")]
#[test]
fn an_output_without_its_own_rollback_fails_with_its_accepted_revision() {
    let mut fixture = running();
    let other = fixture.base.assignment("C").project;
    let server = &mut fixture.base.server;
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    let mut next = previous.clone();
    for name in ["A", "B"] {
        next.assignments.get_mut(name).unwrap().project = other.clone();
    }
    server.set_desired(&next).unwrap();
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &enabled, &["A".to_owned()].into());
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let accepted = server.revision;
    server.events = Default::default();
    assert!(
        server
            .reject_assignment(
                &Subject::Group("desk".into()),
                RejectedCode::ActivationFailed,
                "test"
            )
            .unwrap()
    );
    let rollback = server.revision;
    assert!(rollback > accepted);
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Failed, rollback),
            ("B".to_owned(), TransactionPhase::Failed, accepted),
        ]
    );
}

/// Review K3 NB2 (the `failed` branch of H N24): the running Shared process
/// of A and B takes a property change live, but delivery fails after the
/// intent is saved. No launch is owed for A or B: each ends with exactly one
/// `failed` of the accepted revision, and the command is not an error.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_reconcile_fails_each_output_without_a_launch() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    super::output_sets::with_properties(&server.desired["A"].project);
    let mut next = server.desired_edit();
    for name in ["A", "B"] {
        next.assignments.get_mut(name).unwrap().properties.insert(
            "tint".into(),
            wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]),
        );
    }
    fixture.peer.shutdown(std::net::Shutdown::Both).unwrap();
    let enabled = server.enabled.clone();
    server.events = Default::default();
    let accepted = server.revision + 1;
    server
        .commit_desired(
            &next,
            enabled,
            &Intent {
                touched: ["A", "B"].map(String::from).into(),
                again: BTreeSet::new(),
                start: true,
                asked: crate::manager_runtime::attempt::Asked::Edit,
                chosen: BTreeSet::new(),
            },
        )
        .expect("accepted: the failure is per output, not the answer");
    assert_eq!(server.revision, accepted);
    assert_eq!(planned_group(server, &["A", "B"]), "desk");
    assert!(server.launches().is_empty());
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Failed, accepted),
            ("B".to_owned(), TransactionPhase::Failed, accepted),
        ]
    );
}

/// Review K3 NB5: a change that waits for the previous generation's
/// retirement (here in its backoff) can launch only with the delegated
/// capability. Without it the launch never runs: the change ends with one
/// `failed` instead of owing its event for ever.
#[test]
fn a_waiting_launch_without_the_capability_ends_failed() {
    let mut fixture = super::super::tests::Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.enabled.insert("CPU-1".into());
    server.test_failed("CPU-1", Instant::now());
    server.owe_transactions(&["CPU-1".to_owned()].into());
    let accepted = server.revision;
    server.events = Default::default();
    server
        .poll_owned_recovery_at(Instant::now() + 2 * crate::restart_policy::RETRY_DELAY)
        .expect("no capability is no manager error");
    assert_eq!(
        terminals(server),
        [("CPU-1".to_owned(), TransactionPhase::Failed, accepted)]
    );
    assert_eq!(server.rejections.owed("CPU-1"), None);
}

/// Review K3 B4. A candidate already launched after backoff still owes its
/// terminal event when the delegated capability is unavailable.
#[test]
fn capability_loss_keeps_a_live_candidate_owed() {
    let mut fixture = super::super::tests::Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut candidate, _peer) = fixture.cpu_worker("CPU-1");
    candidate.stage = Stage::Waiting;
    let server = &mut fixture.server;
    // The CPU fixture starts without a delegated capability.
    server.enabled.insert("CPU-1".into());
    let retired_at = Instant::now() - crate::restart_policy::RETRY_DELAY;
    server.test_failed("CPU-1", retired_at);
    assert!(server.test_take_restart("CPU-1", Instant::now()));
    server.candidates.insert("CPU-1".into(), candidate);
    server.owe_transactions(&["CPU-1".to_owned()].into());
    let accepted = server.revision;
    server.events = Default::default();
    server
        .poll_owned_recovery()
        .expect("the live candidate can finish without a new launch");
    assert!(terminals(server).is_empty(), "{:?}", terminals(server));
    assert_eq!(server.rejections.owed("CPU-1"), Some(accepted));
}

#[cfg(target_os = "linux")]
fn lose_group_capability(fixture: &mut RuntimeFixture) {
    let assignment = fixture.base.assignment("C");
    let server = &mut fixture.base.server;
    let ticket = server.state.reserve_group_root().unwrap();
    server.recovery.require_group_capability().unwrap();
    // The fixture's delegated directory lacks the cgroup interfaces, so
    // creating a scope for another output revokes the capability.
    server
        .recovery
        .register(&assignment, ticket)
        .expect_err("the stand-in delegated directory cannot create a scope");
    assert!(server.recovery.require_group_capability().is_err());
}

/// Review K3 B4. An owed Shared launch waits for the previous generation to
/// retire, then fails each member's change if the capability is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_group_launch_without_the_capability_ends_failed() {
    let mut fixture = restart_fixture();
    fixture
        .base
        .server
        .recovery
        .test_capability(&fixture.base.root);

    let mut previous = fixture.group.take().unwrap();
    previous.stopping = true;
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), previous);
    let launch = Launch::Group("desk".into());
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let accepted = server.revision;
    lose_group_capability(&mut fixture);
    let server = &mut fixture.base.server;
    server.events = Default::default();

    server.poll_owned_recovery().unwrap();
    assert!(terminals(server).is_empty(), "the old root is still held");
    assert!(server.launches().contains(&launch));

    let mut gone = server.groups.remove("desk").unwrap();
    kill_root(&mut gone);
    server
        .test_extinguish(RESTART_KEY, gone.worker.ticket.request, Instant::now())
        .unwrap();
    for name in ["A", "B"] {
        server.state.cancel(name);
    }
    server
        .poll_owned_recovery()
        .expect("a failed owed launch is reported on its outputs");
    let mut events = terminals(server);
    events.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        events,
        [
            ("A".to_owned(), TransactionPhase::Failed, accepted),
            ("B".to_owned(), TransactionPhase::Failed, accepted),
        ]
    );
    assert!(!server.launches().contains(&launch));
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), None);
        assert_eq!(
            server.state.outputs[name]
                .last_failure
                .as_ref()
                .map(|problem| &problem.code),
            Some(&wlr_control::protocol::ProblemCode::LaunchFailed),
            "{name} reports the launch failure"
        );
    }
}

/// Review K3 B4. An old independent backoff cannot fail the debt of a
/// Shared generation already preparing its members' first frames.
#[cfg(target_os = "linux")]
#[test]
fn capability_loss_keeps_a_started_shared_generation_owed() {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    let group = server.groups.get_mut("desk").unwrap();
    // Keep the launched root and model the group before any first frame.
    group.worker.stage = Stage::Prepared;
    group.audio_permitted = false;
    for member in &mut group.members {
        member.stage = MemberStage::Waiting;
        member.committed = false;
        member.historical_presents = 0;
        member.actual_confirmed = false;
    }
    server.test_failed("A", Instant::now());
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let accepted = server.revision;
    lose_group_capability(&mut fixture);
    let server = &mut fixture.base.server;
    server.events = Default::default();

    server.poll_owned_recovery().unwrap();
    let events = terminals(server);
    assert!(events.is_empty(), "unexpected terminal events: {events:?}");
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(accepted));
    }
}
