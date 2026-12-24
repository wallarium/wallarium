//! Each problem the manager writes into status carries its stable code
//! (decision `protocol/status-error-codes`), and the boot Store keeps it.

use super::*;
use wlr_control::protocol::{
    Applied, Event, ManagerSettings, Problem, ProblemCode, RejectedCode, Reply, Stage as WireStage,
    Status, TransactionPhase,
};

fn wire_status(server: &Server) -> Status {
    server.wire_status(&mut crate::manager_runtime::control::WireCache::default())
}

fn output<'a>(status: &'a Status, name: &str) -> &'a wlr_control::protocol::OutputStatus {
    status.outputs.iter().find(|o| o.name == name).unwrap()
}

fn start_output(server: &mut Server, name: &str) -> u64 {
    let frame = run_accepted(
        server,
        Request::Start {
            outputs: outputs(Some(name)),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = frame
    else {
        panic!("expected accepted start, got {frame:?}");
    };
    revision
}

fn report_clean_memory_exhaustion(peer: &mut UnixStream, request: u64) {
    send(
        peer,
        &json!({"event":"retired","request":request,"clean":true,"ok":false,
            "error":"browser scope ran out of memory","exhausted":"memory"}),
    )
    .unwrap();
}

fn assert_memory_exhaustion_failed_once(server: &Server, name: &str, accepted: u64) {
    let status = wire_status(server);
    let output = output(&status, name);
    assert_eq!(output.stage, WireStage::Stopped);
    assert!(output.recovery.is_none(), "{:?}", output.recovery);
    assert_eq!(
        output.last_failure.as_ref().map(|failure| &failure.code),
        Some(&ProblemCode::ResourceExhausted)
    );
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                message: Some(message),
                applied: None,
                ..
            }] if output == name && *revision == accepted && message.contains("memory limit reached")
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(name), None);
}

#[test]
fn clean_memory_exhaustion_during_reconnect_fails_the_accepted_start_once() {
    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    fixture.install(vec![assignment]);
    let (worker, mut peer) = fixture.failing_worker(OUTPUT);
    let request = worker.ticket.request;
    let sequence = worker.sequence + 1;
    let server = &mut fixture.server;
    server.enabled.insert(OUTPUT.into());
    server.state.outputs.get_mut(OUTPUT).unwrap().running = true;
    server.active.insert(OUTPUT.into(), worker);

    send(
        &mut peer,
        &json!({"event":"waiting-for-output","request":request,"preflight":"waiting for output"}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.active[OUTPUT].stage, Stage::Waiting);
    send(
        &mut peer,
        &json!({"event":"configuring","request":request,"sequence":sequence}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.active[OUTPUT].stage, Stage::Preparing);
    let accepted = start_output(server, OUTPUT);
    assert_eq!(server.rejections.owed(OUTPUT), Some(accepted));
    assert!(transaction_events(server).is_empty());

    report_clean_memory_exhaustion(&mut peer, request);
    server.poll().unwrap();
    let worker = server.active.get_mut(OUTPUT).unwrap();
    worker.owned.request_stop().unwrap();
    wait_for_cpu_worker_exit(worker);
    server.poll().unwrap();
    server.settle_transactions();
    server.poll().unwrap();
    server.settle_transactions();

    assert!(!server.state.outputs[OUTPUT].running);
    assert_memory_exhaustion_failed_once(server, OUTPUT, accepted);
}

#[test]
fn clean_memory_exhaustion_during_first_confirmation_stops_without_recovery() {
    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    let (worker, mut peer) = fixture.failing_worker(OUTPUT);
    group_runtime::transitions::seam::hand_in_output_candidate(worker);
    let server = &mut fixture.server;
    server.desired.insert(OUTPUT.into(), assignment);
    let accepted = start_output(server, OUTPUT);
    assert!(server.active.is_empty());
    assert_eq!(server.rejections.owed(OUTPUT), Some(accepted));
    let request = server.candidates[OUTPUT].ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1}),
    ] {
        send(&mut peer, &event).unwrap();
    }
    server.poll().unwrap();
    assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);
    assert!(server.state.outputs[OUTPUT].confirmed.is_none());
    assert!(transaction_events(server).is_empty());

    report_clean_memory_exhaustion(&mut peer, request);
    server.poll().unwrap();
    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    assert!(worker.exit.is_none());
    wait_for_cpu_worker_exit(worker);
    server.poll().unwrap();
    server.settle_transactions();
    server.poll().unwrap();
    server.settle_transactions();

    assert!(server.candidates.is_empty());
    assert!(!server.state.outputs[OUTPUT].running);
    assert_memory_exhaustion_failed_once(server, OUTPUT, accepted);
}

fn web_assignment(fixture: &Fixture, name: &str) -> Assignment {
    let assignment = fixture.assignment(name);
    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    fs::write(assignment.project.join("index.html"), b"<!doctype html>").unwrap();
    assignment
}

fn submit_candidate_frame(server: &mut Server, name: &str, peer: &mut UnixStream) {
    let request = server.candidates[name].ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
    ] {
        send(peer, &event).unwrap();
    }
    server.poll().unwrap();
}

fn confirm_candidate_frame(server: &mut Server, name: &str, peer: &mut UnixStream) {
    let candidate = server
        .candidates
        .get(name)
        .expect("candidate must reach confirmation");
    assert_eq!(candidate.stage, Stage::Confirming);
    send(
        peer,
        &json!({"event":"first-present-submitted","request":candidate.ticket.request,
            "sequence":candidate.sequence,"confirmation":1}),
    )
    .unwrap();
    server.poll().unwrap();
    server.settle_transactions();
}

fn start_confirming_web_candidate(fixture: &mut Fixture, name: &str) -> (u64, UnixStream) {
    let assignment = web_assignment(fixture, name);
    let (worker, mut peer) = fixture.failing_worker(name);
    group_runtime::transitions::seam::hand_in_output_candidate(worker);
    let server = &mut fixture.server;
    server.desired.insert(name.into(), assignment);
    let accepted = start_output(server, name);
    let ticket = server.candidates[name].ticket;
    server.recovery.test_hold_unfenced_generation(name, ticket);
    submit_candidate_frame(server, name, &mut peer);
    assert_eq!(server.candidates[name].stage, Stage::Confirming);
    assert!(server.active.is_empty());
    assert!(server.state.outputs[name].confirmed.is_none());
    assert_eq!(server.rejections.owed(name), Some(accepted));
    assert!(transaction_events(server).is_empty());
    (accepted, peer)
}

fn reap_fake_process(worker: &mut Worker) {
    // Leave the receipt in the socket and let the manager observe the exit.
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn clean_memory_exhaustion_of_retiring_web_worker_preserves_handoff_in_either_poll_order() {
    const OUTPUT: &str = "A";
    for recovery_first in [false, true] {
        let mut fixture = Fixture::new();
        let old = web_assignment(&fixture, OUTPUT);
        let replacement = Assignment {
            output: OUTPUT.into(),
            ..web_assignment(&fixture, "NEXT")
        };
        fixture.install(vec![old]);
        let (mut worker, mut old_peer) = fixture.hung_worker(OUTPUT);
        let (candidate, mut next_peer) = fixture.cpu_worker(OUTPUT);
        group_runtime::transitions::seam::hand_in_output_candidate(candidate);
        let server = &mut fixture.server;
        server.enabled.insert(OUTPUT.into());
        let state = server.state.outputs.get_mut(OUTPUT).unwrap();
        state.running = true;
        state.connection = crate::manager::Connection::Present;
        worker.ticket = server.state.reserve_group_root().unwrap();
        worker.launched.takes_pointer = true;
        worker.launched.pointer_enabled = true;
        let old_ticket = worker.ticket;
        server
            .recovery
            .test_hold_unfenced_generation(OUTPUT, old_ticket);
        server.active.insert(OUTPUT.into(), worker);

        let reply = run_accepted(
            server,
            apply_request(std::slice::from_ref(&replacement), Some(OUTPUT), None),
        )
        .unwrap();
        let ServerFrame::Result {
            reply: Reply::Accepted { revision, .. },
            ..
        } = reply
        else {
            panic!("expected accepted replacement, got {reply:?}");
        };
        submit_candidate_frame(server, OUTPUT, &mut next_peer);
        assert_eq!(server.candidates[OUTPUT].stage, Stage::RetiringOld);
        assert_eq!(server.rejections.owed(OUTPUT), Some(revision));
        let worker = server.active.get_mut(OUTPUT).unwrap();
        assert_eq!(worker.stage, Stage::Retiring);
        assert!(server.recovery.closed(old_ticket));
        report_clean_memory_exhaustion(&mut old_peer, old_ticket.request);
        worker.owned.force_stop_for_test();
        reap_fake_process(worker);

        // Recovery can observe an exit between candidate polls.
        if recovery_first {
            server.poll_owned_recovery_saved().unwrap();
        }
        server.poll().unwrap();
        assert_eq!(
            server.candidates.get(OUTPUT).map(|worker| worker.stage),
            Some(Stage::Confirming),
            "recovery_first={recovery_first}, status={:?}",
            output(&wire_status(server), OUTPUT)
        );
        confirm_candidate_frame(server, OUTPUT, &mut next_peer);

        let status = wire_status(server);
        let shown = output(&status, OUTPUT);
        assert_eq!(shown.stage, WireStage::Active);
        assert_eq!(
            server.state.outputs[OUTPUT].confirmed.as_ref(),
            Some(&replacement)
        );
        assert!(shown.recovery.is_none(), "{:?}", shown.recovery);
        let failure = shown.last_failure.as_ref().expect("old worker failure");
        assert_eq!(failure.code, ProblemCode::ResourceExhausted);
        let events = transaction_events(server);
        assert!(
            matches!(events.as_slice(), [Event::Transaction {
                output, phase: TransactionPhase::Committed, revision: committed,
                applied: Some(Applied::FirstFrame), ..
            }] if output == OUTPUT && *committed == revision),
            "{events:?}"
        );
        assert_eq!(server.rejections.owed(OUTPUT), None);
    }
}

#[test]
fn clean_memory_exhaustion_of_superseded_confirmation_preserves_pointer_change_debt() {
    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let (started, mut old_peer) = start_confirming_web_candidate(&mut fixture, OUTPUT);
    let (replacement, mut next_peer) = fixture.cpu_worker(OUTPUT);
    group_runtime::transitions::seam::hand_in_output_candidate(replacement);
    let server = &mut fixture.server;
    let old_ticket = server.candidates[OUTPUT].ticket;
    assert!(server.candidates[OUTPUT].launched.pointer_enabled);

    let reply = run_accepted(
        server,
        Request::SetSettings {
            manager: ManagerSettings {
                pointer: Some(false),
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
        panic!("expected accepted pointer change, got {reply:?}");
    };
    let changed = status.revision;
    assert!(changed > started);
    assert_eq!(server.rejections.owed(OUTPUT), Some(changed));
    assert!(
        server
            .launches()
            .contains(&group_runtime::Launch::Output(OUTPUT.into()))
    );
    assert_eq!(server.candidates[OUTPUT].ticket, old_ticket);
    assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);

    report_clean_memory_exhaustion(&mut old_peer, old_ticket.request);
    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    worker.owned.request_stop().unwrap();
    reap_fake_process(worker);
    server.poll().unwrap();
    let next_request = server.candidates[OUTPUT].ticket.request;
    assert_ne!(next_request, old_ticket.request);
    assert!(!server.candidates[OUTPUT].launched.pointer_enabled);
    submit_candidate_frame(server, OUTPUT, &mut next_peer);
    confirm_candidate_frame(server, OUTPUT, &mut next_peer);

    assert_eq!(server.active[OUTPUT].ticket.request, next_request);
    let events = transaction_events(server);
    assert!(
        matches!(events.as_slice(), [
            Event::Transaction {
                output: superseded_output, phase: TransactionPhase::Failed, revision: superseded,
                code: Some(RejectedCode::Superseded), applied: None, ..
            },
            Event::Transaction {
                output: shown_output, phase: TransactionPhase::Committed, revision: committed,
                code: None, applied: Some(Applied::FirstFrame), ..
            },
        ] if superseded_output == OUTPUT && *superseded == started
            && shown_output == OUTPUT && *committed == changed),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(OUTPUT), None);
}

#[test]
fn clean_memory_exhaustion_at_reconnect_deadline_settles_start() {
    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let assignment = web_assignment(&fixture, OUTPUT);
    fixture.install(vec![assignment]);
    let (worker, mut peer) = fixture.hung_worker(OUTPUT);
    let ticket = worker.ticket;
    let sequence = worker.sequence + 1;
    let server = &mut fixture.server;
    server.enabled.insert(OUTPUT.into());
    server.state.outputs.get_mut(OUTPUT).unwrap().running = true;
    server
        .recovery
        .test_hold_unfenced_generation(OUTPUT, ticket);
    server.active.insert(OUTPUT.into(), worker);

    send(
        &mut peer,
        &json!({"event":"waiting-for-output","request":ticket.request,"preflight":"waiting for output"}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.active[OUTPUT].stage, Stage::Waiting);
    send(
        &mut peer,
        &json!({"event":"configuring","request":ticket.request,"sequence":sequence}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.active[OUTPUT].stage, Stage::Preparing);
    let accepted = start_output(server, OUTPUT);
    assert_eq!(server.rejections.owed(OUTPUT), Some(accepted));
    assert!(transaction_events(server).is_empty());

    server.active.get_mut(OUTPUT).unwrap().deadline = Some(Instant::now());
    report_clean_memory_exhaustion(&mut peer, ticket.request);
    server.poll().unwrap();
    let worker = server
        .active
        .values_mut()
        .chain(&mut server.quarantine)
        .find(|worker| worker.ticket == ticket)
        .expect("the process is still owned until exit");
    assert!(worker.reported_clean_exhaustion());
    assert!(worker.exit.is_none());
    worker.owned.force_stop_for_test();
    reap_fake_process(worker);
    server.poll().unwrap();
    server.settle_transactions();
    server.poll().unwrap();
    server.settle_transactions();

    assert!(!server.state.outputs[OUTPUT].running);
    assert_memory_exhaustion_failed_once(server, OUTPUT, accepted);
}

#[test]
fn clean_memory_exhaustion_queued_at_first_confirmation_deadline_stops_without_recovery() {
    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let (accepted, mut peer) = start_confirming_web_candidate(&mut fixture, OUTPUT);
    let server = &mut fixture.server;
    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    worker.deadline = Some(Instant::now());
    report_clean_memory_exhaustion(&mut peer, worker.ticket.request);
    worker.owned.request_stop().unwrap();
    reap_fake_process(worker);

    server.poll().unwrap();
    server.settle_transactions();
    server.poll().unwrap();
    server.settle_transactions();

    assert!(server.candidates.is_empty());
    assert!(!server.state.outputs[OUTPUT].running);
    assert_memory_exhaustion_failed_once(server, OUTPUT, accepted);
}

#[test]
fn status_code_crashed_display_process_needs_recover_as_process_exited() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, _peer) = fixture.cpu_worker("A");
    worker.owned.force_stop_for_test();
    wait_for_cpu_worker_exit(&mut worker);
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    fixture.server.poll().unwrap();
    let status = wire_status(&fixture.server);
    let a = output(&status, "A");
    assert_eq!(a.stage, WireStage::RecoveryRequired);
    let recovery = a.recovery.as_ref().expect("recover is needed");
    assert_eq!(recovery.code, ProblemCode::ProcessExited, "{recovery:?}");
    assert!(
        recovery
            .message
            .as_deref()
            .is_some_and(|message| message.contains("ended unexpectedly")),
        "{recovery:?}"
    );
    assert_eq!(
        a.last_failure.as_ref().map(|p| &p.code),
        Some(&ProblemCode::ProcessExited)
    );
    // The boot Store keeps the code (V3).
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["version"], crate::config::STORE_VERSION);
    assert_eq!(saved["failures"]["A"]["code"], "process-exited");
}

#[test]
fn status_code_web_worker_memory_exhaustion_survives_retirement() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, mut peer) = fixture.failing_worker("A");
    let error = "browser scope ran out of memory";
    send(
        &mut peer,
        &json!({"event":"retired","request":worker.ticket.request,
            "clean":true,"ok":false,"error":error,"exhausted":"memory"}),
    )
    .unwrap();
    drop(peer);
    worker.owned.request_stop().unwrap();
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        fixture.server.poll().unwrap();
        if !fixture.server.active.contains_key("A") {
            break;
        }
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }

    let status = wire_status(&fixture.server);
    let a = output(&status, "A");
    // Confirmed cleanup needs no recovery; the reason stays as the last failure.
    assert_eq!(a.stage, WireStage::Stopped);
    assert!(a.recovery.is_none());
    let failure = a.last_failure.as_ref().expect("retirement failure");
    assert_eq!(failure.code, ProblemCode::ResourceExhausted);
    let message = failure.message.as_deref().expect("retirement diagnostic");
    assert!(message.starts_with("memory limit reached; "), "{message}");
    assert!(
        message.contains("active worker ended unexpectedly"),
        "{message}"
    );
    assert!(message.contains(error), "{message}");
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["failures"]["A"]["code"], "resource-exhausted");
    assert_eq!(saved["failures"]["A"]["message"], message);
}

#[test]
fn status_code_web_worker_memory_exhaustion_survives_requested_stop() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let (worker, mut peer) = fixture.failing_worker("A");
    let request = worker.ticket.request;
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    fixture.stop_request(Some("A")).unwrap();
    assert_eq!(fixture.server.active["A"].stage, Stage::Retiring);
    expect_stop_command(&mut peer);
    let error = "browser scope ran out of memory";
    send(
        &mut peer,
        &json!({"event":"retired","request":request,
            "clean":true,"ok":false,"error":error,"exhausted":"memory"}),
    )
    .unwrap();
    drop(peer);

    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.server.active.contains_key("A") {
        fixture.server.poll().unwrap();
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }

    let status = wire_status(&fixture.server);
    let a = output(&status, "A");
    let failure = a
        .last_failure
        .as_ref()
        .expect("resource exhaustion recorded");
    assert_eq!(failure.code, ProblemCode::ResourceExhausted);
    let message = failure.message.as_deref().expect("retirement diagnostic");
    assert!(message.starts_with("memory limit reached; "), "{message}");
    assert!(message.contains(error), "{message}");
    assert_eq!(a.stage, WireStage::Stopped);
    assert!(a.recovery.is_none(), "{:?}", a.recovery);
    assert!(fixture.server.quarantine.is_empty());
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    assert_eq!(saved["failures"]["A"]["code"], "resource-exhausted");
}

#[test]
fn status_code_failed_candidate_keeps_memory_exhaustion_when_cleanup_is_unconfirmed() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert("A".into());
    let ticket = fixture
        .server
        .state
        .begin(assignment, Instant::now())
        .unwrap();
    let (mut worker, mut peer) = fixture.failing_worker("A");
    worker.ticket = ticket;
    worker.stage = Stage::Waiting;
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":false,"ok":false,
            "error":"browser scope ran out of memory","exhausted":"memory"}),
    )
    .unwrap();
    fixture
        .server
        .recovery
        .test_hold_unfenced_generation("A", ticket);
    fixture.server.candidates.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    fixture.server.poll().unwrap();
    assert!(fixture.server.candidates.is_empty());
    assert_eq!(fixture.server.quarantine[0].stage, Stage::Failed);
    let status = wire_status(&fixture.server);
    let a = output(&status, "A");
    assert_eq!(a.stage, WireStage::RecoveryRequired);
    let recovery = a.recovery.as_ref().expect("recover is needed");
    assert_eq!(recovery.code, ProblemCode::ResourceExhausted);
    assert_eq!(a.last_failure.as_ref(), Some(recovery));
}

#[cfg(target_os = "linux")]
#[test]
fn status_code_owned_recovery_keeps_memory_exhaustion_on_first_observed_exit() {
    for stage in [Stage::Failed, Stage::Active, Stage::Retiring] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        let (mut worker, mut peer) = fixture.failing_worker("A");
        worker.stage = stage;
        if stage == Stage::Failed {
            worker.ticket = fixture
                .server
                .state
                .begin(assignment, Instant::now())
                .unwrap();
        }
        send(
            &mut peer,
            &json!({"event":"retired","request":worker.ticket.request,"clean":true,"ok":false,
                "error":"browser scope ran out of memory","exhausted":"memory"}),
        )
        .unwrap();
        let worker = hold_ending_worker(&mut fixture, worker, false);
        assert!(worker.exhausted.is_none());
        if stage == Stage::Failed {
            fixture.server.candidates.insert("A".into(), worker);
        } else {
            fixture.server.active.insert("A".into(), worker);
            fixture.server.state.outputs.get_mut("A").unwrap().running = true;
        }
        fixture.server.persist(None, true).unwrap();

        fixture.server.poll_owned_recovery_saved().unwrap();
        assert!(fixture.server.active.is_empty());
        assert!(fixture.server.candidates.is_empty());
        assert!(fixture.server.quarantine.is_empty());
        assert!(!fixture.server.recovery.has_owners());
        assert!(fixture.server.state.outputs["A"].pending.is_none());
        let status = wire_status(&fixture.server);
        let a = output(&status, "A");
        let failure = a.last_failure.as_ref().expect("retirement failure");
        assert_eq!(failure.code, ProblemCode::ResourceExhausted, "{stage:?}");
        // The receipt confirms cleanup, so neither stage requires recovery.
        assert!(a.recovery.is_none(), "{stage:?}");
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["failures"]["A"]["code"], "resource-exhausted");
        assert_eq!(saved["runtime_active"], false);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn status_code_quarantined_worker_reports_late_memory_exhaustion() {
    for recovery_first in [false, true] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment]);
        let (mut worker, mut peer) = fixture.failing_worker("A");
        worker.stage = Stage::CleanupUnconfirmed;
        send(
            &mut peer,
            &json!({"event":"retired","request":worker.ticket.request,"clean":true,"ok":false,
                "error":"browser scope ran out of memory","exhausted":"memory"}),
        )
        .unwrap();
        let worker = hold_ending_worker(&mut fixture, worker, false);
        fixture.server.doubt_end(
            worker.ticket.request,
            ProblemCode::ObservationFailed,
            "control failed",
        );
        fixture.server.quarantine.push(worker);
        fixture.server.persist(None, true).unwrap();

        if recovery_first {
            fixture.server.poll_owned_recovery_saved().unwrap();
        } else {
            fixture.server.poll().unwrap();
        }
        assert!(fixture.server.quarantine.is_empty());
        let status = wire_status(&fixture.server);
        let a = output(&status, "A");
        // The receipt proved the end after all.
        assert_eq!(a.recovery, None);
        let failure = a.last_failure.as_ref().expect("the reported limit");
        assert_eq!(failure.code, ProblemCode::ResourceExhausted);
    }
}

#[test]
fn status_code_retired_process_without_cleanup_receipt_is_cleanup_unconfirmed() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let (worker, peer) = fixture.cpu_worker("A");
    fixture
        .server
        .recovery
        .test_hold_unfenced_generation("A", worker.ticket);
    // The control channel closes: the manager retires the process, which
    // exits without a cleanup receipt (as in
    // `worker_exit_fault_eof_then_exit_preserves_first_error_and_unconfirmed_owner`).
    drop(peer);
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();
    fixture.server.poll().unwrap();
    let retiring = fixture.server.active.get_mut("A").unwrap();
    assert_eq!(retiring.stage, Stage::Retiring);
    wait_for_cpu_worker_exit(retiring);
    fixture.server.poll().unwrap();
    assert_eq!(fixture.server.quarantine.len(), 1);
    let status = wire_status(&fixture.server);
    let a = output(&status, "A");
    assert_eq!(a.stage, WireStage::RecoveryRequired);
    assert_eq!(
        a.recovery.as_ref().map(|p| &p.code),
        Some(&ProblemCode::CleanupUnconfirmed),
        "{:?}",
        a.recovery
    );
}

#[test]
fn status_code_unconfirmed_previous_manager_is_named_on_each_output() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    // A process of the previous manager still runs.
    fixture.server.persist(None, true).unwrap();
    let state = fixture.root.join("state");
    let spare = fixture.root.join("spare");
    let placeholder = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    drop(std::mem::replace(&mut fixture.server, placeholder));
    let mut restarted = Server::restore(
        Store::reopen(&state).unwrap(),
        &state,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    restarted.enter_service(
        service_recovery::synthetic_bootstrap(&restarted.store, &state, 100),
        owned_scope::Recovery::default(),
        Some(previous::Previous::for_test(&state, std::process::id())),
    );
    restarted.memory_roots = memory_roots(&fixture.root);
    let status = wire_status(&restarted);
    assert!(status.previous_owner_unconfirmed);
    let a = output(&status, "A");
    assert_eq!(a.stage, WireStage::RecoveryRequired);
    assert_eq!(
        a.recovery.as_ref().map(|p| &p.code),
        Some(&ProblemCode::PreviousManagerUnconfirmed),
        "{:?}",
        a.recovery
    );
}

#[test]
fn status_code_survives_a_manager_restart_and_a_saved_text_is_refused() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture
        .server
        .state
        .failed("A", ProblemCode::LaunchFailed, "spawn refused")
        .unwrap();
    fixture.server.persist(None, false).unwrap();
    let state = fixture.root.join("state");
    let spare = fixture.root.join("spare");
    let placeholder = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    let old = std::mem::replace(&mut fixture.server, placeholder);
    // The Store keeps the problem as an object.
    let doc: Value = serde_json::from_slice(&old.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        doc["failures"]["A"],
        json!({"code":"launch-failed","message":"spawn refused"})
    );
    drop(old);
    let mut restarted = Server::restore(
        Store::reopen(&state).unwrap(),
        &state,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    restarted.memory_roots = memory_roots(&fixture.root);
    assert_eq!(
        output(&wire_status(&restarted), "A").last_failure,
        Some(Problem::new(ProblemCode::LaunchFailed, "spawn refused"))
    );
    // No migration: a failure text (the form before the codes) is refused.
    assert!(crate::config::saved_failure(&json!("spawn refused")).is_err());
    assert!(crate::config::saved_failure(&json!({"code":"launch-failed"})).is_err());
    assert!(crate::config::saved_failure(&doc["failures"]["A"]).is_ok());
}

#[test]
fn status_code_script_worker_missing_wins_over_the_site_code() {
    let reason = format!(
        "preparation failed: {}",
        crate::manager::SCRIPT_WORKER_MISSING
    );
    assert_eq!(
        crate::manager::problem(ProblemCode::ActivationFailed, &reason).code,
        ProblemCode::ScriptWorkerMissing
    );
    assert_eq!(
        crate::manager::problem(ProblemCode::ActivationFailed, "shader did not compile").code,
        ProblemCode::ActivationFailed
    );
}

#[test]
fn status_diagnostics_fit_the_store_without_splitting_utf8() {
    let limit = wlr_control::protocol::MAX_PROBLEM_MESSAGE_BYTES;
    let prefix = "a".repeat(limit - 1);
    let problem = crate::manager::problem(ProblemCode::LaunchFailed, &format!("{prefix}é"));
    let cut = format!("{}…", "a".repeat(limit - "…".len()));
    assert_eq!(problem.message.as_deref(), Some(cut.as_str()));
    assert_eq!(
        crate::config::saved_failure(&json!(problem)).unwrap(),
        problem
    );
}
