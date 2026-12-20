//! Commands check the entire output set before applying it in
//! one accepted revision (decision `protocol/v2-without-groups`). Outputs
//! that need to show or failed to stop each get a transaction. A newer
//! command also ends superseded changes at their original revisions.
//! Outputs in a Shared process have their own commands and properties
//! (decision `shared/auto-topology`).
#[cfg(target_os = "linux")]
use super::topology_command::desk_planner;
#[cfg(target_os = "linux")]
use super::topology_detach::{bind, hand_in, member, process, root, running};
use super::*;
#[cfg(target_os = "linux")]
use crate::manager_runtime::group_runtime::transitions::{group_retiring, seam};
use crate::manager_runtime::{
    intent::{IntentFile, tests::probed},
    tests::{Fixture, run_accepted},
};
use wlr_control::protocol::{
    ApplyMode, Event, OutputInfo, OutputSet, PropertyOutcome, PropertyValue as WireValue,
    RejectedCode, RejectionCode, Reply, Request, ServerFrame, Target, TransactionPhase,
};

fn set(outputs: &[&str]) -> OutputSet {
    OutputSet::new(outputs.iter().map(|output| (*output).to_owned()).collect()).unwrap()
}

fn refused_code(server: &Server, error: &anyhow::Error) -> wlr_control::protocol::ErrorCode {
    super::super::control::error_code(error, server.uncertain)
}

/// A and B, separate outputs, each showing its saved assignment from an
/// active CPU worker. The peers let tests observe commands sent to the workers.
fn two_separate() -> (Fixture, [UnixStream; 2]) {
    with_separate_workers(Fixture::new())
}

fn two_independent() -> (Fixture, [UnixStream; 2]) {
    let mut fixture = Fixture::new();
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    with_separate_workers(fixture)
}

fn with_separate_workers(mut fixture: Fixture) -> (Fixture, [UnixStream; 2]) {
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a, b]);
    let peers = ["A", "B"].map(|name| {
        fixture.server.enabled.insert(name.into());
        let (mut worker, peer) = fixture.cpu_worker(name);
        worker.stage = Stage::Active;
        fixture.server.active.insert(name.into(), worker);
        fixture.server.state.outputs.get_mut(name).unwrap().running = true;
        peer
    });
    (fixture, peers)
}

fn assert_only_a_failed(server: &mut Server, request: Request, reason: &str) {
    let before = server.revision;
    let reply = run_accepted(server, request).expect("saved command is accepted");
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted reply, received {reply:?}");
    };
    assert_eq!(revision, before + 1);
    assert_eq!(server.revision, revision);
    assert_only_a_failed_event(server, revision, reason);
}

fn assert_only_a_failed_event(server: &Server, revision: u64, reason: &str) {
    let mut events = server
        .events
        .iter()
        .filter(|event| matches!(event, Event::Transaction { revision: event_revision, .. } if *event_revision == revision));
    let first = events.next();
    assert!(
        matches!(
            first,
            Some(Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::ActivationFailed),
                message: Some(message),
                applied: None,
                ..
            }) if output == "A" && message.contains(reason)
        ),
        "expected failed(A) at revision {revision}, received {first:?}"
    );
    assert_eq!(
        events.next(),
        None,
        "only A gets a transaction event at the accepted revision"
    );
    assert!(server.rejections.owed("A").is_none() && server.rejections.owed("B").is_none());
}

fn owe_a_and_b(server: &mut Server) -> u64 {
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.revision
}

fn assert_a_and_b_superseded(server: &Server, revision: u64) {
    let events: Vec<_> = server
        .events
        .iter()
        .filter(|event| matches!(event, Event::Transaction { revision: r, .. } if *r == revision))
        .collect();
    assert_eq!(events.len(), 2, "one terminal event per output: {events:?}");
    for output in ["A", "B"] {
        let expected = Event::Transaction {
            output: output.to_owned(),
            phase: TransactionPhase::Failed,
            revision,
            code: Some(RejectedCode::Superseded),
            message: Some(format!(
                "superseded by a newer change (revision {})",
                server.revision
            )),
            applied: None,
        };
        assert!(
            events.contains(&&expected),
            "missing {expected:?} in {events:?}"
        );
    }
}

fn read_stop(peer: &mut UnixStream, command: &str) -> Value {
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let message = receive(peer, MAX_BYTES).unwrap();
    assert_eq!(message["command"], command);
    message
}

#[test]
fn stopping_separate_outputs_reports_only_the_failed_worker() {
    let (mut fixture, [a, mut b]) = two_independent();
    drop(a);
    let server = &mut fixture.server;
    let previous = owe_a_and_b(server);
    let reason = format!(
        "stopping owned worker {} on A",
        server.active["A"].owned.id()
    );
    assert_only_a_failed(
        server,
        Request::Stop {
            outputs: Some(set(&["A", "B"])),
        },
        &reason,
    );
    assert_a_and_b_superseded(server, previous);
    assert!(server.enabled.is_empty());
    read_stop(&mut b, "stop");
}

#[test]
fn forgetting_disconnected_outputs_reports_only_the_failed_worker() {
    let (mut fixture, [a, mut b]) = two_independent();
    drop(a);
    let server = &mut fixture.server;
    for worker in server.active.values_mut() {
        worker.stage = Stage::Waiting;
    }
    for name in ["A", "B"] {
        assert!(!server.output_connected(name));
    }
    let previous = owe_a_and_b(server);
    let reason = format!(
        "stopping owned worker {} on A",
        server.active["A"].owned.id()
    );
    assert_only_a_failed(
        server,
        Request::ForgetOutput {
            outputs: set(&["A", "B"]),
        },
        &reason,
    );
    assert_a_and_b_superseded(server, previous);
    assert_eq!(transactions(server).len(), 3);
    assert!(server.desired.is_empty());
    read_stop(&mut b, "stop");
}

/// Without an intent directory the registry is written in the boot Store
/// on the manager thread, so its failure is the command's diagnostic.
#[test]
fn forgetting_outputs_reports_the_failed_stop_even_if_the_registry_save_fails() {
    let (mut fixture, [a, mut b]) = two_independent();
    drop(a);
    let server = &mut fixture.server;
    // Without an owner, C can be settled on the next poll.
    server.state.outputs.entry("C".into()).or_default();
    let seen: [OutputInfo; 3] = ["A", "B", "C"].map(|name| {
        serde_json::from_value(json!({"name":name,"scale":1.0,"transform":"normal"})).unwrap()
    });
    assert!(server.seen_outputs.observe(&seen, true));
    server.seen_outputs.observe(&[], true);
    server.save_output_registry().unwrap();
    // The forget command's own save passes; the registry write after it
    // meets a directory where its file should be.
    let registry = fixture.root.join("state").join("outputs.json");
    std::fs::remove_file(&registry).unwrap();
    std::fs::create_dir(&registry).unwrap();
    let server = &mut fixture.server;
    let offered = server.revision + 1;
    let reason = format!(
        "stopping owned worker {} on A",
        server.active["A"].owned.id()
    );
    let reply = run_accepted(
        server,
        Request::ForgetOutput {
            outputs: set(&["A", "B", "C"]),
        },
    )
    .expect("the saved forget command is accepted");
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, status },
        ..
    } = reply
    else {
        panic!("expected accepted reply, received {reply:?}");
    };
    assert_eq!(revision, offered);
    assert_eq!(status.revision, revision);
    assert!(status.outputs.iter().all(|output| output.name != "C"));
    assert!(server.state.outputs.contains_key("C"));
    let problem = status
        .last_error
        .as_ref()
        .expect("the registry write failed");
    assert!(
        problem
            .message
            .as_deref()
            .is_some_and(|message| message.contains("saving the output registry")),
        "{problem:?}"
    );
    assert!(!status.durability_unknown);
    assert!(server.desired.is_empty());
    assert_only_a_failed_event(server, revision, &reason);
    assert_eq!(
        transactions(server),
        [(String::from("A"), TransactionPhase::Failed)]
    );
    read_stop(&mut b, "stop");
}

/// In the boot Store, a registry write whose directory sync is unproven
/// after `forget-output` leaves the manager's durability unknown.
#[test]
fn forget_registry_sync_failure_in_boot_store_marks_durability_unknown() {
    let mut fixture = Fixture::new();
    let server = &mut fixture.server;
    let seen: OutputInfo =
        serde_json::from_value(json!({"name":"A","scale":1.0,"transform":"normal"})).unwrap();
    assert!(server.seen_outputs.observe(&[seen], true));
    server.store.fail_next_directory_sync();
    server.save_registry_after_forget();
    assert!(server.uncertain);
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert!(status.durability_unknown);
}

/// In the intent directory the registry is written by the intent writer
/// after the command replied: its failure is journaled and changes
/// neither the reply nor the manager's diagnostics.
#[test]
fn forget_registry_write_failure_in_intent_dir_is_journal_only() {
    let (mut fixture, [a, mut b]) = two_independent();
    drop(a);
    let (intent, probes) = probed(
        &fixture.root.join("intent"),
        false,
        Some(IntentFile::Outputs),
    );
    let server = &mut fixture.server;
    let seen: [OutputInfo; 2] = ["A", "B"].map(|name| {
        serde_json::from_value(json!({"name":name,"scale":1.0,"transform":"normal"})).unwrap()
    });
    assert!(server.seen_outputs.observe(&seen, true));
    server.seen_outputs.observe(&[], true);
    server.intent = Some(intent);
    let reply = run_accepted(
        server,
        Request::ForgetOutput {
            outputs: set(&["A", "B"]),
        },
    )
    .expect("the saved forget command is accepted");
    let ServerFrame::Result {
        reply: Reply::Accepted { status, .. },
        ..
    } = reply
    else {
        panic!("expected accepted reply, received {reply:?}");
    };
    let writes = probes.writes(server.intent.as_ref().unwrap());
    assert_eq!(
        writes.iter().map(|(file, _)| *file).collect::<Vec<_>>(),
        [IntentFile::Outputs],
        "the registry write was tried"
    );
    assert!(!fixture.root.join("intent").join("outputs.json").exists());
    assert!(!status.durability_unknown);
    assert!(status.last_error.is_none(), "{:?}", status.last_error);
    assert!(!server.uncertain);
    read_stop(&mut b, "stop");
}

#[test]
fn forgetting_accepts_the_intent_even_if_settling_cannot_save() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.seen_outputs.observe(&[], true);
    // The intent consumes the last revision. Dropping A's state record then
    // fails before a write, so disk durability is still known.
    server.revision = u64::MAX - 1;
    let reply = run_accepted(
        server,
        Request::ForgetOutput {
            outputs: set(&["A"]),
        },
    )
    .expect("the saved forget command is accepted");
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, status },
        ..
    } = reply
    else {
        panic!("expected accepted reply, received {reply:?}");
    };
    assert_eq!(revision, u64::MAX);
    assert!(!status.durability_unknown);
    assert!(status.last_error.is_none());
    assert!(server.state.outputs.contains_key("A"));

    server
        .poll()
        .expect("cleanup failure is reported in status");
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(status.revision, revision);
    assert!(!status.durability_unknown);
    let error = status
        .last_error
        .expect("settling failure in manager status");
    assert_eq!(
        error.code,
        wlr_control::protocol::ProblemCode::InternalError
    );
    assert!(
        error
            .message
            .as_deref()
            .is_some_and(|message| message.contains("manager revision exhausted")),
        "{error:?}"
    );
    assert!(server.desired.is_empty());
    assert!(transactions(server).is_empty());
}

/// `start` of a set of two separate outputs: one accepted revision, one
/// `committed` per output; a set with an unknown output changes nothing.
#[test]
fn a_set_of_two_outputs_starts_in_one_revision_with_an_event_each() {
    let (mut fixture, _peers) = two_separate();
    let server = &mut fixture.server;
    let revision = server.revision;
    let error = run_accepted(
        server,
        Request::Start {
            outputs: Some(set(&["A", "NOPE"])),
        },
    )
    .unwrap_err();
    assert_eq!(
        refused_code(server, &error),
        wlr_control::protocol::ErrorCode::UnknownOutput,
        "{error:#}"
    );
    assert_eq!(server.revision, revision, "nothing was accepted");
    run_accepted(
        server,
        Request::Start {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .expect("the set is accepted");
    assert_eq!(server.revision, revision + 1, "one revision for the set");
    assert_eq!(
        events(server, TransactionPhase::Committed),
        ["A", "B"],
        "one committed per output"
    );
    assert_eq!(transactions(server).len(), 2, "and nothing else");
}

/// `stop` of a set: one revision, both outputs off; a set with an unknown
/// output stops nothing.
#[test]
fn a_set_of_two_outputs_stops_in_one_revision() {
    let (mut fixture, _peers) = two_separate();
    let server = &mut fixture.server;
    let revision = server.revision;
    let error = run_accepted(
        server,
        Request::Stop {
            outputs: Some(set(&["B", "NOPE"])),
        },
    )
    .unwrap_err();
    assert_eq!(
        refused_code(server, &error),
        wlr_control::protocol::ErrorCode::UnknownOutput,
        "{error:#}"
    );
    assert_eq!(server.revision, revision);
    assert!(server.enabled.contains("B"), "nothing stopped");
    run_accepted(
        server,
        Request::Stop {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .expect("the set is accepted");
    assert_eq!(server.revision, revision + 1);
    assert!(server.enabled.is_empty());
}

/// `pause` and `resume` of a set: both outputs, or none when one is
/// unknown.
#[test]
fn a_set_of_two_outputs_pauses_and_resumes_together() {
    let (mut fixture, _peers) = two_separate();
    let server = &mut fixture.server;
    let error = run_accepted(
        server,
        Request::Pause {
            outputs: Some(set(&["A", "NOPE"])),
        },
    )
    .unwrap_err();
    assert_eq!(
        refused_code(server, &error),
        wlr_control::protocol::ErrorCode::UnknownOutput,
        "{error:#}"
    );
    assert!(!server.desktop.manual_paused("A"), "nothing paused");
    run_accepted(
        server,
        Request::Pause {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .unwrap();
    assert!(server.desktop.manual_paused("A") && server.desktop.manual_paused("B"));
    run_accepted(
        server,
        Request::Resume {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .unwrap();
    assert!(!server.desktop.manual_paused("A") && !server.desktop.manual_paused("B"));
}

#[test]
fn apply_refuses_the_whole_set_if_any_assignment_is_missing() {
    let (mut fixture, _peers) = two_separate();
    let mut assignment = fixture.server.desired["A"].clone();
    assignment.fps -= 1;
    let config = serde_json::from_slice(
        &Config {
            assignments: vec![assignment],
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    let server = &mut fixture.server;
    let revision = server.revision;
    let before = server.desired["A"].fps;
    let error = run_accepted(
        server,
        Request::Apply {
            config,
            outputs: Some(set(&["A", "B"])),
        },
    )
    .unwrap_err();
    assert_eq!(
        refused_code(server, &error),
        wlr_control::protocol::ErrorCode::UnknownOutput
    );
    assert_eq!(server.revision, revision);
    assert_eq!(server.desired["A"].fps, before);
}

/// The running Shared process "desk" over A and B, both members active and
/// shown on their surfaces.
#[cfg(target_os = "linux")]
fn shown_desk() -> RuntimeFixture {
    let mut fixture = running();
    let server = &mut fixture.base.server;
    for name in ["A", "B"] {
        bind(server, name);
    }
    for member in &mut server.groups.get_mut("desk").unwrap().members {
        member.stage = MemberStage::Active;
    }
    fixture
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_shared_outputs_with_a_closed_root_keeps_their_cleanup_barrier() {
    desk_planner();
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let previous = owe_a_and_b(server);
    let old_root = root(server);
    server.groups.get_mut("desk").unwrap().worker.closed = true;

    let reply = run_accepted(
        server,
        Request::Stop {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .unwrap();
    assert!(matches!(reply, ServerFrame::Result {
        reply: Reply::Accepted { revision, .. }, ..
    } if revision == previous + 1));
    assert_a_and_b_superseded(server, previous);
    assert!(server.enabled.is_empty());
    assert_eq!(root(server), old_root);
    assert!(group_retiring(&server.groups["desk"]));
    assert!(server.recovery.has_output(RESTART_KEY));
    server.output_owners_invariant().unwrap();
    for name in ["A", "B"] {
        let member = member(server, name);
        assert!(member.stop_requested);
        assert_eq!(member.stage, MemberStage::Active);
        assert!(member.stop_nonce.is_none() && member.deadline.is_none());
        assert!(!server.owners(name).has_process());
        assert!(server.output_held_by_group(name));
    }
    assert!(received_commands(&mut fixture.peer).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_shared_outputs_reports_only_the_failed_member() {
    desk_planner();
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let previous = owe_a_and_b(server);
    seam::fail_next_member_stop("A");
    assert_only_a_failed(
        server,
        Request::Stop {
            outputs: Some(set(&["A", "B"])),
        },
        "controlled member stop failure on A",
    );
    assert_a_and_b_superseded(server, previous);
    assert!(server.enabled.is_empty());
    let a = member(server, "A");
    assert!(a.stop_requested);
    assert_eq!(a.stage, MemberStage::Active);
    assert!(a.stop_nonce.is_none() && a.deadline.is_none());
    assert!(server.output_held_by_group("A"));
    assert!(!server.owners("A").has_process());
    assert_eq!(
        read_stop(&mut fixture.peer, "shared-stop-member")["output"],
        "B"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_shared_candidate_after_handoff_reports_only_the_failed_member() {
    desk_planner();
    let mut fixture = super::mbb::MbbFixture::new();
    fixture.arm();
    let previous = owe_a_and_b(fixture.server());
    fixture.present_all();
    received_commands(&mut fixture.runtime.peer);

    let server = fixture.server();
    seam::fail_next_member_stop("A");
    assert_only_a_failed(
        server,
        Request::Stop {
            outputs: Some(set(&["A", "B"])),
        },
        "controlled member stop failure on A",
    );
    assert_a_and_b_superseded(server, previous);
    let candidate = &server.group_candidates["desk"];
    assert!(!candidate.stopping);
    assert_eq!(candidate.members[1].expected.address.output, "B");
    assert_eq!(candidate.members[1].stage, MemberStage::Detaching);
    assert_eq!(
        received_commands(&mut fixture.runtime.peer),
        ["shared-stop-member"]
    );
}

#[test]
fn removing_assignments_reports_only_the_failed_owner() {
    let (mut fixture, [a, mut b]) = two_independent();
    drop(a);
    let server = &mut fixture.server;
    let previous = owe_a_and_b(server);
    let reason = format!(
        "stopping owned worker {} on A",
        server.active["A"].owned.id()
    );
    assert_only_a_failed(
        server,
        Request::RemoveAssignment {
            outputs: set(&["A", "B"]),
        },
        &reason,
    );
    assert_a_and_b_superseded(server, previous);
    assert!(server.desired.is_empty());
    read_stop(&mut b, "stop");
}

#[cfg(target_os = "linux")]
#[test]
fn removing_assignments_reports_only_the_failed_shared_member() {
    desk_planner();
    for separating in [false, true] {
        let mut fixture = shown_desk();
        let server = &mut fixture.base.server;
        if separating {
            // The running members outlive their old plan and are released
            // by reconcile.
            server.separating.insert("desk".to_owned());
            server.shared_desired = None;
        }
        let previous = owe_a_and_b(server);
        seam::fail_next_member_stop("A");
        assert_only_a_failed(
            server,
            Request::RemoveAssignment {
                outputs: set(&["A", "B"]),
            },
            "controlled member stop failure on A",
        );
        assert_a_and_b_superseded(server, previous);
        assert!(server.desired.is_empty());
        assert_eq!(
            read_stop(&mut fixture.peer, "shared-stop-member")["output"],
            "B"
        );
    }
}

/// Per member of "desk": paused by the desktop policy the root gets, and
/// whether its source is paused (nobody shows).
#[cfg(target_os = "linux")]
fn desk_pause(server: &Server) -> (BTreeMap<String, bool>, bool) {
    let (members, source) = server.groups["desk"]
        .desktop_targets(&server.desktop, &server.desired)
        .expect("a running group takes desktop policy");
    let members = members
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| {
            (
                name.clone(),
                crate::manager::member_policy(value).unwrap().0,
            )
        })
        .collect();
    (members, source)
}

/// Transition 4: pause of one output of a Shared process — its member stops
/// showing, the other shows on, the process lives; pause of both pauses the
/// source (decision `shared/pause-unattached-source`); resume brings the
/// picture back without a restart.
#[cfg(target_os = "linux")]
#[test]
fn pause_of_one_output_of_a_shared_process_keeps_the_other_showing() {
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let before = root(server);
    run_accepted(
        server,
        Request::Pause {
            outputs: Some(set(&["A"])),
        },
    )
    .unwrap();
    let (members, source) = desk_pause(server);
    assert_eq!(
        members,
        BTreeMap::from([("A".to_owned(), true), ("B".to_owned(), false)])
    );
    assert!(!source, "B still shows: the source runs");
    assert_eq!(root(server), before, "the process lives");
    run_accepted(
        server,
        Request::Pause {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .unwrap();
    let (members, source) = desk_pause(server);
    assert!(members.values().all(|paused| *paused));
    assert!(source, "nobody shows: the source pauses");
    run_accepted(
        server,
        Request::Resume {
            outputs: Some(set(&["A", "B"])),
        },
    )
    .unwrap();
    let (members, source) = desk_pause(server);
    assert!(members.values().all(|paused| !*paused));
    assert!(!source);
    assert_eq!(root(server), before, "resume restarted nothing");
}

/// Transition 2 by `remove-assignment` of one output of a Shared process:
/// its member leaves (`Release`), the other stays in the same process.
#[cfg(target_os = "linux")]
#[test]
fn removing_one_output_of_a_shared_process_does_not_restart_the_other() {
    desk_planner();
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let before = root(server);
    let revision = server.revision;
    run_accepted(
        server,
        Request::RemoveAssignment {
            outputs: set(&["B"]),
        },
    )
    .expect("accepted");
    assert_eq!(server.revision, revision + 1);
    assert!(!server.desired.contains_key("B"));
    assert!(member(server, "B").stop_requested, "B's member leaves");
    assert!(!member(server, "A").stop_requested, "A is not touched");
    assert_eq!(root(server), before, "A's process was not restarted");
    assert!(server.candidates.is_empty() && server.launches.is_empty());
}

/// `stop` of one output of a Shared process takes only its member off.
#[cfg(target_os = "linux")]
#[test]
fn stopping_one_output_of_a_shared_process_does_not_restart_the_other() {
    desk_planner();
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let before = root(server);
    run_accepted(
        server,
        Request::Stop {
            outputs: Some(set(&["B"])),
        },
    )
    .expect("accepted");
    assert!(!server.enabled.contains("B") && server.enabled.contains("A"));
    assert!(member(server, "B").stop_requested);
    assert!(!member(server, "A").stop_requested);
    assert_eq!(root(server), before);
    assert!(server.launches.is_empty());
    assert!(
        transactions(server).is_empty(),
        "a successful stop ends at accepted"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_member_retirement_timeout_fails_the_accepted_removal_once() {
    use wlr_control::protocol::ProblemCode;

    for request in [
        Request::Stop {
            outputs: Some(set(&["B"])),
        },
        Request::RemoveAssignment {
            outputs: set(&["B"]),
        },
    ] {
        desk_planner();
        let mut fixture = shown_desk();
        let server = &mut fixture.base.server;
        let ServerFrame::Result {
            reply: Reply::Accepted { revision, .. },
            ..
        } = run_accepted(server, request).unwrap()
        else {
            panic!("expected accepted removal");
        };
        assert_eq!(
            read_stop(&mut fixture.peer, "shared-stop-member")["output"],
            "B"
        );
        assert!(transactions(server).is_empty());
        let group = server.groups.get_mut("desk").unwrap();
        let detaching = group
            .members
            .iter_mut()
            .find(|member| member.expected.address.output == "B")
            .unwrap();
        assert_eq!(detaching.stage, MemberStage::Detaching);
        detaching.deadline = Some(Instant::now());

        server.poll_groups().unwrap();
        server.poll_groups().unwrap();

        let events: Vec<_> = server.events.iter().filter(|event| matches!(event,
            Event::Transaction { revision: event_revision, .. } if *event_revision == revision
        )).collect();
        assert!(
            matches!(events.as_slice(), [Event::Transaction {
            output, phase: TransactionPhase::Failed, code: Some(RejectedCode::ActivationFailed),
            message: Some(message), applied: None, ..
        }] if output == "B" && message.starts_with("owned worker retirement deadline elapsed")),
            "expected one failed transaction at revision {revision}, got {events:?}"
        );
        assert_eq!(
            server.state.outputs["B"]
                .recovery_required
                .as_ref()
                .unwrap()
                .code,
            ProblemCode::CleanupUnconfirmed
        );
        assert_eq!(member(server, "A").stage, MemberStage::Active);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_shared_output_and_an_unknown_output_are_refused_together() {
    desk_planner();
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let revision = server.revision;
    let outputs = Some(set(&["B", "NOPE"]));
    for request in [
        Request::Start {
            outputs: outputs.clone(),
        },
        Request::Recover {
            outputs: outputs.clone(),
        },
        Request::Stop { outputs },
    ] {
        let error = run_accepted(server, request).unwrap_err();
        assert_eq!(
            refused_code(server, &error),
            wlr_control::protocol::ErrorCode::UnknownOutput
        );
    }
    assert_eq!(server.revision, revision);
    assert!(server.enabled.contains("B"));
    assert!(!member(server, "B").stop_requested);
}

/// Gives the fixture project two colors its scene takes live.
pub(super) fn with_properties(project: &Path) {
    fs::create_dir_all(project.join("models")).unwrap();
    for model in ["a.json", "b.json"] {
        fs::write(project.join("models").join(model), b"{}").unwrap();
    }
    fs::write(
        project.join("project.json"),
        serde_json::to_vec(
            &json!({"type":"scene","file":"scene.json","general":{"properties":{
                "tint":{"type":"color","value":"1 1 1","text":"Tint","order":1},
                "accent":{"type":"color","value":"1 1 1","text":"Accent","order":2}
            }}}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        project.join("scene.json"),
        serde_json::to_vec(
            &json!({"general":{"orthogonalprojection":{"width":64,"height":64}},
            "objects":[{"image":"models/a.json","color":{"user":"tint","value":"1 1 1"}},
                       {"image":"models/b.json","color":{"user":"accent","value":"1 1 1"}}]}),
        )
        .unwrap(),
    )
    .unwrap();
}

fn tint(outputs: &[&str], mode: ApplyMode) -> Request {
    Request::SetProperty {
        outputs: set(outputs),
        values: BTreeMap::from([("tint".to_owned(), WireValue::Color([1.0, 0.0, 0.0]))]),
        mode,
    }
}

#[test]
fn a_mixed_reset_reports_the_result_of_restoring_the_unchanged_output() {
    use wlr_control::protocol::Applied;

    for (socket_open, existing_debt) in [(true, false), (false, false), (true, true), (false, true)]
    {
        let (mut fixture, [_a, mut b]) = two_separate();
        let path = fixture.root.join("not-an-engine");
        fs::write(&path, b"not executable").unwrap();
        if existing_debt {
            // The replacement must wait for an older candidate's cleanup
            // while B's current worker still shows and takes previews.
            let (mut retiring, _peer) = fixture.cpu_worker("B");
            retiring.stage = Stage::CleanupUnconfirmed;
            fixture.server.quarantine.push(retiring);
        }
        let server = &mut fixture.server;
        server.engine = File::open(path).unwrap();
        for output in ["A", "B"] {
            with_properties(&server.desired[output].project);
        }
        server.desired.get_mut("A").unwrap().properties.insert(
            "tint".into(),
            wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]),
        );
        server.state.outputs.get_mut("A").unwrap().confirmed = Some(server.desired["A"].clone());
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        run_accepted(server, tint(&["B"], ApplyMode::Preview)).expect("B previews red");
        let preview = receive(&mut b, 4096).expect("B receives the preview");
        assert_eq!(
            preview["property"]["value"],
            json!({"type":"color","value":[1.0,0.0,0.0]})
        );
        let previous = existing_debt.then(|| {
            let mut next = server.desired["B"].clone();
            next.fps -= 1;
            let wire = next.to_wire();
            let reply = run_accepted(server, Request::set_assignment(wire).unwrap())
                .expect("B's replacement is accepted while cleanup is pending");
            let ServerFrame::Result {
                reply: Reply::Accepted { revision, .. },
                ..
            } = reply
            else {
                panic!("expected accepted reply, received {reply:?}");
            };
            assert_eq!(server.rejections.owed("B"), Some(revision));
            assert!(transactions(server).is_empty());
            revision
        });
        let b = if socket_open {
            Some(b)
        } else {
            drop(b);
            None
        };
        let accepted = server.revision + 1;
        let ServerFrame::Result {
            reply: Reply::Property { outcome, revisions },
            ..
        } = run_accepted(
            server,
            Request::ResetProperties {
                outputs: set(&["A", "B"]),
                names: Some(vec!["tint".into()]),
            },
        )
        .expect("delivery failures are reported per output after accept")
        else {
            panic!("expected a property reply");
        };
        assert_eq!(outcome, PropertyOutcome::Reprepared);
        assert_eq!(server.revision, accepted);
        assert!(!server.candidates.contains_key("B"));
        assert_eq!(revisions.len(), if socket_open { 1 } else { 0 });
        if let Some(mut b) = b {
            let command = receive(&mut b, 4096).expect("B receives the restoration");
            assert_eq!(command["command"], "set-property");
            assert_eq!(command["property"]["name"], "tint");
            assert_eq!(command["property"]["revision"], revisions["tint"]);
            assert_eq!(
                command["property"]["value"],
                json!({"type":"color","value":[1.0,1.0,1.0]})
            );
        }
        server.settle_transactions();
        let mut outcomes = BTreeMap::new();
        for event in server.events.iter() {
            let Event::Transaction {
                output,
                phase,
                revision,
                message,
                code,
                applied,
            } = event
            else {
                continue;
            };
            if output == "B" && Some(*revision) == previous {
                assert!(!outcomes.contains_key(&("B", accepted)));
                let expected = format!("superseded by a newer change (revision {accepted})");
                assert_eq!(message.as_deref(), Some(expected.as_str()));
            }
            assert!(
                outcomes
                    .insert((output.as_str(), *revision), (*phase, *applied, *code))
                    .is_none(),
                "duplicate terminal event: {event:?}"
            );
        }
        let failed = (
            TransactionPhase::Failed,
            None,
            Some(RejectedCode::ActivationFailed),
        );
        let expected_b = if socket_open {
            (TransactionPhase::Committed, Some(Applied::Live), None)
        } else {
            failed
        };
        let mut expected =
            BTreeMap::from([(("A", accepted), failed), (("B", accepted), expected_b)]);
        if let Some(previous) = previous {
            assert!(previous < accepted);
            expected.insert(
                ("B", previous),
                (
                    TransactionPhase::Failed,
                    None,
                    Some(RejectedCode::Superseded),
                ),
            );
        }
        assert_eq!(
            outcomes, expected,
            "socket open: {socket_open}, existing debt: {existing_debt}"
        );
        assert!(!server.rejections.owes("B"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_mixed_reset_leaves_the_transaction_to_apply_when_the_plan_changes() {
    use crate::manager_runtime::topology::{PlannedProcess, TopologyPlan};
    use crate::manager_runtime::topology_apply::merge::seam::plan_with;
    use std::cell::Cell;
    use wlr_control::protocol::SeparateReason;

    for launch_fails in [true, false] {
        let mut fixture = running();
        with_properties(&fixture.base.server.desired["A"].project);
        let candidate = if launch_fails {
            let path = fixture.base.root.join("not-an-engine");
            fs::write(&path, b"not executable").unwrap();
            fixture.base.server.engine = File::open(path).unwrap();
            None
        } else {
            Some(hand_in(&mut fixture, "B"))
        };
        let server = &mut fixture.base.server;
        server.desired.get_mut("A").unwrap().properties.insert(
            "tint".into(),
            wlr_content::PropertyValue::Color([1.0, 1.0, 1.0]),
        );
        run_accepted(server, tint(&["B"], ApplyMode::Preview)).expect("B previews on desk");
        assert!(server.is_previewed("@shared:desk", "tint"));

        let calls = Cell::new(0);
        plan_with(move |_, _, _| {
            let call = calls.get();
            calls.set(call + 1);
            // The restore selection keeps both members. Apply's plan, which
            // its commit reuses after accept, moves B to its own process.
            let processes = if call < 1 {
                vec![PlannedProcess::Shared {
                    id: "desk".into(),
                    outputs: ["A", "B"].map(String::from).into(),
                }]
            } else {
                vec![
                    PlannedProcess::Shared {
                        id: "desk".into(),
                        outputs: vec!["A".into()],
                    },
                    PlannedProcess::Separate {
                        output: "B".into(),
                        reason: SeparateReason::RecipeDiffers,
                    },
                ]
            };
            TopologyPlan { processes }
        });
        let accepted = server.revision + 1;
        let reply = run_accepted(
            server,
            Request::ResetProperties {
                outputs: set(&["A", "B"]),
                names: Some(vec!["tint".into()]),
            },
        )
        .expect("reset accepted");
        assert!(matches!(
            reply,
            ServerFrame::Result {
                reply: Reply::Property {
                    outcome: PropertyOutcome::Reprepared,
                    ..
                },
                ..
            }
        ));
        assert!(server.desired_group_of("B").is_none());

        let phase = if let Some(mut peer) = candidate {
            assert_eq!(server.rejections.owed("B"), Some(accepted));
            super::topology_detach::first_frame(server, &mut peer, "B");
            super::topology_detach::member_stopped(&mut fixture, "B");
            super::topology_detach::confirm(&mut fixture.base.server, &mut peer, "B");
            TransactionPhase::Committed
        } else {
            TransactionPhase::Failed
        };
        let events: Vec<_> = fixture
            .base
            .server
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Transaction {
                    output,
                    phase,
                    revision,
                    ..
                } if output == "B" && *revision == accepted => Some(*phase),
                _ => None,
            })
            .collect();
        assert_eq!(
            events,
            [phase],
            "one terminal event for B at revision {accepted}"
        );
    }
}

#[test]
fn a_new_debt_supersedes_a_held_property_transaction() {
    for fails_during_apply in [false, true] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("B");
        fixture.install(vec![assignment]);
        let server = &mut fixture.server;
        let previous = server.revision;
        let accepted = previous + 1;
        server.owe_transactions(&["B".to_owned()].into());

        let restore = server
            .hold_property_transactions(["B".to_owned()].into(), accepted, |server| {
                assert_eq!(server.rejections.owed("B"), None);
                server.revision = accepted;
                server.owe_transactions(&["B".to_owned()].into());
                // A later service write does not change the debt's accepted revision.
                server.revision += 1;
                if fails_during_apply {
                    server.fail_outputs(
                        &["B".to_owned()],
                        RejectedCode::ActivationFailed,
                        "test failure",
                    );
                }
                Ok(())
            })
            .unwrap();
        assert!(restore.is_empty());

        let mut events = server
            .events
            .iter()
            .filter(|event| matches!(event, Event::Transaction { .. }));
        assert_eq!(
            events.next(),
            Some(&Event::Transaction {
                output: "B".into(),
                phase: TransactionPhase::Failed,
                revision: previous,
                message: Some(format!(
                    "superseded by a newer change (revision {accepted})"
                )),
                code: Some(RejectedCode::Superseded),
                applied: None,
            }),
            "the older debt is superseded before any outcome for the new debt"
        );
        if fails_during_apply {
            assert!(matches!(
                events.next(),
                Some(Event::Transaction { output, phase: TransactionPhase::Failed, revision, .. })
                    if output == "B" && *revision == accepted
            ));
        }
        assert_eq!(events.next(), None);
        assert_eq!(
            server.rejections.owed("B"),
            (!fails_during_apply).then_some(accepted)
        );
    }
}

#[test]
fn a_repreparing_set_property_restores_an_unchanged_independent_output() {
    let (mut fixture, [_a, mut b]) = two_separate();
    let path = fixture.root.join("not-an-engine");
    fs::write(&path, b"not executable").unwrap();
    let server = &mut fixture.server;
    server.engine = File::open(path).unwrap();
    for output in ["A", "B"] {
        with_properties(&server.desired[output].project);
    }
    fs::write(
        server.desired["A"].project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},
             "objects":[{"image":"models/a.json","effects":[{"passes":[
                 {"constantshadervalues":{"color":{"user":"tint","value":"1 1 1"}}}
             ]}]}]}"#,
    )
    .unwrap();
    server.desired.get_mut("B").unwrap().properties.insert(
        "tint".into(),
        wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]),
    );
    server.state.outputs.get_mut("B").unwrap().confirmed = Some(server.desired["B"].clone());
    server.note_previewed("B", ["tint".into()]);
    b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Property { outcome, revisions },
        ..
    } = run_accepted(server, tint(&["A", "B"], ApplyMode::Commit)).expect("property set accepted")
    else {
        panic!("expected a property reply");
    };
    assert_eq!(outcome, PropertyOutcome::Reprepared);
    let command = receive(&mut b, 4096).expect("B receives the saved tint");
    assert_eq!(command["property"]["revision"], revisions["tint"]);
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    assert_eq!(
        transactions(server),
        [
            ("A".to_owned(), TransactionPhase::Failed),
            ("B".to_owned(), TransactionPhase::Committed)
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_mixed_reset_reuses_the_shared_property_revision_on_the_separate_worker() {
    let mut fixture = shown_desk();
    let assignment = fixture.base.assignment("C");
    with_properties(&assignment.project);
    let (mut worker, mut separate) = fixture.base.cpu_worker("C");
    worker.stage = Stage::Active;
    let server = &mut fixture.base.server;
    with_properties(&server.desired["A"].project);
    let mut desired = server.desired_edit();
    desired.assignments.insert("C".into(), assignment.clone());
    server.set_desired(&desired).unwrap();
    let separate_state = server.state.outputs.entry("C".into()).or_default();
    separate_state.confirmed = Some(assignment);
    separate_state.running = true;
    server.active.insert("C".into(), worker);
    server.enabled.insert("C".into());
    for peer in [&fixture.peer, &separate] {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    }
    run_accepted(server, tint(&["A", "B"], ApplyMode::Commit))
        .expect("save red on the Shared root");
    receive(&mut fixture.peer, 4096).expect("the Shared root receives red");
    run_accepted(server, tint(&["C"], ApplyMode::Preview))
        .expect("preview red on the separate worker");
    receive(&mut separate, 4096).expect("the separate worker previews red");
    server.events = Default::default();

    let ServerFrame::Result {
        reply: Reply::Property { revisions, .. },
        ..
    } = run_accepted(
        server,
        Request::ResetProperties {
            outputs: set(&["A", "B", "C"]),
            names: Some(vec!["tint".into()]),
        },
    )
    .expect("reset accepted")
    else {
        panic!("expected a property reply");
    };
    assert_eq!(revisions.len(), 1);
    for peer in [&mut fixture.peer, &mut separate] {
        let command = receive(peer, 4096).expect("both workers receive the saved default");
        assert_eq!(command["property"]["revision"], revisions["tint"]);
        assert_eq!(
            command["property"]["value"],
            json!({"type":"color","value":[1.0,1.0,1.0]})
        );
    }
    assert_eq!(events(server, TransactionPhase::Committed), ["A", "B", "C"]);
    assert_eq!(transactions(server).len(), 3);
}

#[test]
fn a_set_preview_names_one_revision_per_property_for_every_process() {
    use crate::manager_runtime::properties::WorkerPropertyResult;

    let (mut fixture, mut peers) = two_separate();
    let server = &mut fixture.server;
    for (output, peer) in ["A", "B"].into_iter().zip(&peers) {
        with_properties(&server.desired[output].project);
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    }
    let blue = [0.0, 0.0, 1.0];
    let red = [1.0, 0.0, 0.0];
    server
        .desired
        .get_mut("A")
        .unwrap()
        .properties
        .insert("tint".into(), wlr_content::PropertyValue::Color(blue));

    let mut previous_revision = 0;
    for (request, expected, is_preview) in [
        (tint(&["A", "B"], ApplyMode::Preview), [red, red], true),
        (
            Request::RevertPreview {
                outputs: set(&["A", "B"]),
            },
            [blue, [1.0, 1.0, 1.0]],
            true,
        ),
        (tint(&["A", "B"], ApplyMode::Commit), [red, red], false),
    ] {
        let ServerFrame::Result {
            reply: Reply::Property { outcome, revisions },
            ..
        } = run_accepted(server, request).expect("property command succeeded")
        else {
            panic!("expected a property reply");
        };
        assert_eq!(outcome, PropertyOutcome::Applied);
        let revision = revisions["tint"];
        assert!(revision > previous_revision);
        previous_revision = revision;
        for ((output, peer), expected) in ["A", "B"].into_iter().zip(&mut peers).zip(expected) {
            let command = receive(peer, 4096).unwrap();
            assert_eq!(command["command"], "set-property");
            assert_eq!(command["property"]["name"], "tint");
            assert_eq!(command["property"]["revision"], revision, "worker {output}");
            assert_eq!(
                command["property"]["value"],
                json!({"type":"color","value":expected})
            );
            server.on_worker_property_result(
                output,
                WorkerPropertyResult {
                    revision,
                    name: "tint".into(),
                    outcome: wlr_content::ApplyOutcome::applied(),
                },
            );
            assert!(server.events.iter().any(|event| matches!(event,
                Event::PropertyApplied {
                    target: Target::Output(target), revision: applied_revision, name,
                    value: Some(WireValue::Color(value)), preview, ..
                } if target == output && *applied_revision == revision && name == "tint"
                    && *value == expected && *preview == is_preview
            )));
        }
    }
}

#[test]
fn a_set_revert_keeps_revisions_increasing_when_previewed_names_differ() {
    let (mut fixture, [mut a, mut b]) = two_separate();
    let server = &mut fixture.server;
    for output in ["A", "B"] {
        with_properties(&server.desired[output].project);
    }
    server.note_previewed("A", ["tint".into()]);
    server.note_previewed("B", ["accent".into(), "tint".into()]);
    let ServerFrame::Result {
        reply: Reply::Property { revisions, .. },
        ..
    } = run_accepted(
        server,
        Request::RevertPreview {
            outputs: set(&["A", "B"]),
        },
    )
    .unwrap()
    else {
        panic!("expected a property reply");
    };
    let a_tint = receive(&mut a, 4096).unwrap();
    assert_eq!(a_tint["property"]["revision"], revisions["tint"]);
    let mut inbox = crate::live_properties::PropertyInbox::default();
    for _ in 0..2 {
        let change = receive(&mut b, 4096).unwrap();
        let name = change["property"]["name"].as_str().unwrap();
        assert_eq!(change["property"]["revision"], revisions[name]);
        inbox
            .push(&change["property"])
            .expect("B receives increasing revisions");
    }
    assert_eq!(inbox.take().len(), 2);
}

/// A property commit validates every output before accepting the set or
/// changing any output's saved or live value.
#[test]
fn an_invalid_value_on_one_output_refuses_the_whole_property_set() {
    let (mut fixture, peers) = two_separate();
    let server = &mut fixture.server;
    with_properties(&server.desired["A"].project);
    fs::write(
        server.desired["B"].project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
    )
    .unwrap();
    let revision = server.revision;
    let desired = server.desired.clone();
    let saved = server.store.read().unwrap().unwrap();

    // A takes tint live, but B's project has no tint property.
    let error = run_accepted(server, tint(&["A", "B"], ApplyMode::Commit)).unwrap_err();
    assert_eq!(
        refused_code(server, &error),
        wlr_control::protocol::ErrorCode::PropertyRejected,
        "{error:#}"
    );
    assert_eq!(
        super::super::control::error_body(&error, server.uncertain).rejection,
        Some(RejectionCode::UnknownProperty)
    );
    assert_eq!(server.revision, revision);
    assert_eq!(server.desired, desired);
    assert_eq!(server.store.read().unwrap().unwrap(), saved);
    assert!(transactions(server).is_empty());
    for (name, mut peer) in ["A", "B"].into_iter().zip(peers) {
        peer.set_nonblocking(true).unwrap();
        let read = peer.read(&mut [0]);
        assert!(
            matches!(&read, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "expected an idle worker socket for {name}, got {read:?}"
        );
    }
}

/// Transition 3: a property committed on every output of a Shared process
/// keeps their recipe equal — one revision, the value goes live to the
/// running process, nothing restarts.
#[cfg(target_os = "linux")]
#[test]
fn a_property_on_every_output_of_a_shared_process_goes_live_in_one_revision() {
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let peer = &mut fixture.peer;
    with_properties(&server.desired["A"].project);
    let before = root(server);
    let processes = ["A", "B"].map(|name| process(server, name));
    assert_eq!(
        processes[0].kind,
        wlr_control::protocol::ProcessKind::Shared
    );
    assert_eq!(processes[0].id, processes[1].id);
    let revision = server.revision;
    let ServerFrame::Result {
        reply: Reply::Property { outcome, revisions },
        ..
    } = run_accepted(server, tint(&["A", "B"], ApplyMode::Commit)).expect("accepted")
    else {
        panic!("expected a property reply");
    };
    assert_eq!(outcome, PropertyOutcome::Reprepared);
    assert_eq!(revisions.len(), 1);
    assert_eq!(server.revision, revision + 1, "one revision for the set");
    let red = wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]);
    let document: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    let saved = Config::parse(&serde_json::to_vec(&document["confirmed"]).unwrap()).unwrap();
    for output in ["A", "B"] {
        let assignment = saved
            .assignments
            .iter()
            .find(|assignment| assignment.output == output)
            .unwrap();
        assert_eq!(assignment.properties["tint"], red, "saved tint on {output}");
    }
    for (name, before) in ["A", "B"].into_iter().zip(processes) {
        assert_eq!(process(server, name), before, "process on {name}");
        assert_eq!(server.desired[name].properties["tint"], red);
        let confirmed = server.state.outputs[name].confirmed.as_ref().unwrap();
        assert_eq!(confirmed.properties["tint"], red);
    }
    assert_eq!(
        server.desired_edit().groups[0].members,
        ["A", "B"],
        "both stay in desk"
    );
    assert_eq!(root(server), before, "nothing restarted");
    assert!(
        server.candidates.is_empty()
            && server.group_candidates.is_empty()
            && server.launches.is_empty()
    );
    assert!(!member(server, "A").stop_requested && !member(server, "B").stop_requested);
    assert_eq!(server.running_recipes()["desk"].properties["tint"], red);

    let command = receive(peer, 4096).expect("live tint command");
    assert_eq!(command["command"], "set-property");
    assert_eq!(command["property"]["name"], "tint");
    assert_eq!(command["property"]["revision"], revisions["tint"]);
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    peer.set_nonblocking(true).unwrap();
    let read = peer.read(&mut [0]);
    assert!(
        matches!(&read, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "expected one worker command, got another read result: {read:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_live_tint_and_cap_increase_keep_the_generation_launched_at_sixty() {
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    with_properties(&server.desired["A"].project);
    for assignment in server.desired.values_mut() {
        assignment.fps = 60;
        assignment.fps_mode = wlr_platform::FpsMode::Cap;
        server
            .state
            .outputs
            .get_mut(&assignment.output)
            .unwrap()
            .confirmed = Some(assignment.clone());
    }
    for member in &mut server.groups.get_mut("desk").unwrap().members {
        member.expected.assignment = server.desired[&member.expected.address.output].clone();
    }
    server.sync_shared_desired().unwrap();
    assert!(
        server.groups["desk"]
            .launched_members()
            .all(|(_, assignment)| assignment.fps == 60),
        "the root can still serve the original 60 FPS cap"
    );
    let initial_root = root(server);
    let initial_processes = ["A", "B"].map(|output| process(server, output).id);
    fixture
        .peer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    for fps in [30, 45] {
        server.events = Default::default();
        let mut assignments: Vec<_> = server.desired.values().cloned().collect();
        for assignment in &mut assignments {
            assignment.fps = fps;
            if fps == 45 {
                assignment.properties.insert(
                    "tint".into(),
                    wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]),
                );
            }
        }
        let accepted = server.revision + 1;
        run_accepted(
            server,
            super::super::tests::apply_request(&assignments, None, None),
        )
        .expect("both outputs can take the change live");
        assert_eq!(root(server), initial_root);
        assert_eq!(
            ["A", "B"].map(|output| process(server, output).id),
            initial_processes
        );
        assert!(server.group_candidates.is_empty());
        assert_eq!(server.running_recipes()["desk"].fps, fps);
        assert_eq!(member(server, "A").expected.assignment.fps, 60);
        assert_eq!(
            revisions(server, TransactionPhase::Committed),
            [("A".to_owned(), accepted), ("B".to_owned(), accepted)]
        );
        assert_eq!(transactions(server).len(), 2);
    }
    let command = receive(&mut fixture.peer, 4096).expect("one live tint command");
    assert_eq!(command["command"], "set-property");
    assert_eq!(command["property"]["name"], "tint");
    fixture.peer.set_nonblocking(true).unwrap();
    let read = fixture.peer.read(&mut [0]);
    assert!(matches!(read, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
}

#[cfg(target_os = "linux")]
#[test]
fn a_property_that_needs_preparation_gets_a_new_shared_process() {
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let project = &server.desired["A"].project;
    with_properties(project);
    fs::write(
        project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},
             "objects":[{"image":"models/a.json","effects":[{"passes":[
                 {"constantshadervalues":{"color":{"user":"tint","value":"1 1 1"}}}
             ]}]}]}"#,
    )
    .unwrap();
    let mut assignments = server.desired.clone();
    for assignment in assignments.values_mut() {
        assignment.properties.insert(
            "tint".into(),
            wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]),
        );
    }
    let next = server.planned(&assignments, &server.enabled);
    assert_eq!(next.groups.len(), 1);
    assert_eq!(next.groups[0].members, ["A", "B"]);
    assert_ne!(next.groups[0].id, "desk");
}

#[cfg(target_os = "linux")]
#[test]
fn returning_a_shared_output_to_its_saved_tint_clears_the_preview() {
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let peer = &mut fixture.peer;
    with_properties(&server.desired["A"].project);
    let white = [1.0, 1.0, 1.0];
    let red = [1.0, 0.0, 0.0];
    // Save an explicit override so committing white again leaves the recipe equal.
    for output in ["A", "B"] {
        server
            .desired
            .get_mut(output)
            .unwrap()
            .properties
            .insert("tint".into(), wlr_content::PropertyValue::Color(white));
    }
    server
        .persist(None, true)
        .expect("save white tint for desk");
    let saved = server.store.read().unwrap().unwrap();
    let revision = server.revision;
    let desk_root = root(server);

    for restore_mode in [ApplyMode::Preview, ApplyMode::Commit] {
        for (mode, color) in [(ApplyMode::Preview, red), (restore_mode, white)] {
            let frame = run_accepted(
                server,
                Request::SetProperty {
                    outputs: set(&["A"]),
                    values: BTreeMap::from([("tint".to_owned(), WireValue::Color(color))]),
                    mode,
                },
            )
            .expect("set tint on A");
            let ServerFrame::Result {
                reply: Reply::Property { outcome, revisions },
                ..
            } = frame
            else {
                panic!("expected a property reply for {mode:?} {color:?}, got {frame:?}");
            };
            assert_eq!(outcome, PropertyOutcome::Applied, "{mode:?} {color:?}");

            let command = receive(peer, 4096).unwrap_or_else(|error| {
                panic!("desk worker did not receive tint {color:?} for {mode:?}: {error:#}");
            });
            assert_eq!(command["command"], "set-property");
            assert_eq!(command["property"]["name"], "tint");
            assert_eq!(
                command["property"]["value"],
                json!({"type":"color","value":color}),
                "desk worker tint for {mode:?}"
            );
            let sent_revision = revisions
                .get("tint")
                .expect("reply names the tint revision");
            assert_eq!(command["property"]["revision"], *sent_revision);
        }

        assert_eq!(server.revision, revision, "{restore_mode:?} saves nothing");
        assert_eq!(server.store.read().unwrap().unwrap(), saved);
        assert_eq!(
            root(server),
            desk_root,
            "{restore_mode:?} keeps desk running"
        );

        let frame = run_accepted(
            server,
            Request::RevertPreview {
                outputs: set(&["A"]),
            },
        )
        .expect("revert preview on A");
        assert!(
            matches!(&frame, ServerFrame::Result {
                reply: Reply::Property { outcome: PropertyOutcome::Applied, revisions }, ..
            } if revisions.is_empty()),
            "{restore_mode:?} cleared the preview, got {frame:?}"
        );
    }
}

/// Transition 3: resetting user values on every output keeps the Shared
/// process together and commits each output under one accepted revision.
#[cfg(target_os = "linux")]
#[test]
fn reset_properties_on_both_outputs_of_a_shared_process_is_one_revision() {
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    let peer = &mut fixture.peer;
    with_properties(&server.desired["A"].project);
    run_accepted(server, tint(&["A", "B"], ApplyMode::Commit)).expect("tint commit accepted");
    assert_eq!(
        receive(peer, 4096).unwrap()["property"]["value"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    for name in ["A", "B"] {
        assert!(server.desired[name].properties.contains_key("tint"));
    }
    server.events = Default::default();
    let revision = server.revision;
    let before = root(server);

    let ServerFrame::Result {
        reply:
            Reply::Property {
                outcome,
                revisions: property_revisions,
            },
        ..
    } = run_accepted(
        server,
        Request::ResetProperties {
            outputs: set(&["A", "B"]),
            names: None,
        },
    )
    .expect("reset accepted")
    else {
        panic!("expected a property reply");
    };
    assert_eq!(outcome, PropertyOutcome::Reprepared);
    let command = receive(peer, 4096).expect("live reset command");
    assert_eq!(command["property"]["revision"], property_revisions["tint"]);
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[1.0,1.0,1.0]})
    );
    let accepted = server.revision;
    assert_eq!(accepted, revision + 1);
    for name in ["A", "B"] {
        assert!(!server.desired[name].properties.contains_key("tint"));
        assert!(!member(server, name).stop_requested);
    }
    assert_eq!(server.desired_edit().groups[0].members, ["A", "B"]);
    assert_eq!(root(server), before, "desk keeps its running process");
    assert!(server.running_recipes()["desk"].properties.is_empty());
    // The members already show, so the live reset settles inside the command.
    assert_eq!(
        revisions(server, TransactionPhase::Committed),
        [("A".to_owned(), accepted), ("B".to_owned(), accepted)]
    );
    assert_eq!(transactions(server).len(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn reset_of_a_set_keeps_unchanged_outputs_out_of_the_transaction() {
    desk_planner();
    let mut fixture = shown_desk();
    let server = &mut fixture.base.server;
    with_properties(&server.desired["A"].project);
    // Both members already show white. Only A has a saved override for it.
    server.desired.get_mut("A").unwrap().properties.insert(
        "tint".into(),
        wlr_content::PropertyValue::Color([1.0, 1.0, 1.0]),
    );
    let revision = server.revision;
    let before = root(server);
    let b_ticket = member(server, "B").expected.address.ticket;
    let reset = Request::ResetProperties {
        outputs: set(&["A", "B"]),
        names: None,
    };

    let frame = run_accepted(server, reset.clone()).expect("reset accepted");
    assert!(matches!(
        frame,
        ServerFrame::Result {
            reply: Reply::Property {
                outcome: PropertyOutcome::Reprepared,
                ..
            },
            ..
        }
    ));
    assert_eq!(server.revision, revision + 1);
    assert!(server.desired["A"].properties.is_empty());
    assert_eq!(
        revisions(server, TransactionPhase::Committed),
        [("A".to_owned(), revision + 1)]
    );
    assert_eq!(transactions(server).len(), 1);
    assert_eq!(root(server), before);
    assert_eq!(member(server, "B").expected.address.ticket, b_ticket);
    assert!(!member(server, "B").stop_requested);
    assert!(server.group_candidates.is_empty() && server.launches.is_empty());

    let frame = run_accepted(server, reset).expect("a no-op reset succeeded");
    assert!(matches!(frame, ServerFrame::Result {
        reply: Reply::Property { outcome: PropertyOutcome::Applied, revisions }, ..
    } if revisions.is_empty()));
    assert_eq!(server.revision, revision + 1);
    assert_eq!(transactions(server).len(), 1, "a no-op owes no events");
}

/// Transition 3: a property committed on one output of a Shared process
/// makes its recipe differ: it detaches to a process of its own (A's
/// candidate prepares while its member still shows), B is untouched. A
/// preview on the process before shows on both monitors at once.
#[cfg(target_os = "linux")]
#[test]
fn a_property_on_one_output_of_a_shared_process_detaches_it() {
    let mut fixture = running();
    with_properties(&fixture.base.server.desired["A"].project);
    let mut peer = hand_in(&mut fixture, "A");
    let server = &mut fixture.base.server;
    let before = root(server);
    let frame = run_accepted(server, tint(&["A", "B"], ApplyMode::Preview)).expect("preview");
    assert!(
        matches!(&frame, ServerFrame::Result { reply: Reply::Property { revisions, .. }, .. }
            if revisions.contains_key("tint")),
        "the preview went to the process once: {frame:?}"
    );
    assert!(server.desired["A"].properties.is_empty(), "nothing saved");
    let revision = server.revision;
    server.events = Default::default();
    run_accepted(server, tint(&["A"], ApplyMode::Commit)).expect("accepted");
    assert!(server.desired["A"].properties.contains_key("tint"));
    assert!(server.desired["B"].properties.is_empty());
    assert_eq!(server.desired_edit().groups[0].members, ["B"]);
    assert!(
        server.candidates.contains_key("A"),
        "A's own process prepares"
    );
    assert!(!member(server, "B").stop_requested, "B is not touched");
    assert_eq!(root(server), before);
    super::topology_detach::first_frame(server, &mut peer, "A");
    assert!(
        member(server, "A").stop_requested,
        "A's member leaves after"
    );
    super::topology_detach::member_stopped(&mut fixture, "A");
    let server = &mut fixture.base.server;
    super::topology_detach::confirm(server, &mut peer, "A");
    assert_eq!(root(server), before, "B's process was not restarted");
    assert_eq!(
        revisions(server, TransactionPhase::Committed),
        [("A".to_owned(), revision + 1)],
        "one accepted revision; B owes nothing"
    );
}

/// `(output, phase)` of the `transaction` events in event order.
pub(super) fn transactions(server: &Server) -> Vec<(String, TransactionPhase)> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction { output, phase, .. } => Some((output.clone(), *phase)),
            _ => None,
        })
        .collect()
}

/// `(output, revision)` of the `transaction` events of `phase`, sorted.
#[cfg(target_os = "linux")]
pub(super) fn revisions(server: &Server, phase: TransactionPhase) -> Vec<(String, u64)> {
    let mut outputs: Vec<(String, u64)> = server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase: p,
                revision,
                ..
            } if *p == phase => Some((output.clone(), *revision)),
            _ => None,
        })
        .collect();
    outputs.sort();
    outputs
}

/// Events of `phase` per output, sorted.
pub(super) fn events(server: &Server, phase: TransactionPhase) -> Vec<String> {
    let mut outputs: Vec<String> = server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output, phase: p, ..
            } if *p == phase => Some(output.clone()),
            _ => None,
        })
        .collect();
    outputs.sort();
    outputs
}
